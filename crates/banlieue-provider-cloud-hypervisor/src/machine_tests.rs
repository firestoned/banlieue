// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `machine.rs`, driven against the strict `FakeHost`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::fake::FakeHost;
    use crate::host::HostOps;
    use crate::plan::{MachinePlan, plan_machine};
    use crate::systemd::UnitState;
    use crate::test_fixtures::{config, spec, with_tpm};
    use banlieue_api::common::PowerState;
    use banlieue_api::infrastructure::{
        ChAddressSource, ChBootSource, ChBootSourceKind, CloudHypervisorMachineSpec,
        CloudHypervisorMachineStatus,
    };
    use banlieue_cloud_hypervisor::VmState;
    use std::net::Ipv4Addr;

    const UID: &str = "0f3c9a1e-5b7d-4e2a-9c11-3f2b7a5d9e01";

    const MACHINE_NAME: &str = "m1";
    const HOST_UID: u32 = 2_000_000;

    fn plan_for(spec: &CloudHypervisorMachineSpec) -> MachinePlan {
        plan_machine(UID, MACHINE_NAME, "ch-a", spec, &config(), HOST_UID).unwrap()
    }

    fn tpm_plan() -> MachinePlan {
        let mut s = spec();
        s.tpm_enabled = true;
        plan_machine(UID, MACHINE_NAME, "ch-a", &s, &with_tpm(config()), HOST_UID).unwrap()
    }

    async fn tpm_pass(host: &FakeHost, plan: &MachinePlan) -> Result<Observed> {
        converge(
            host,
            plan,
            "db-01",
            Some("#cloud-config\n"),
            &PowerState::PoweredOn,
        )
        .await
    }

    fn host(plan: &MachinePlan) -> FakeHost {
        FakeHost::new(&["br0"], &[plan.image.as_path()])
    }

    async fn pass(host: &FakeHost, plan: &MachinePlan, desired: &PowerState) -> Observed {
        converge(host, plan, "db-01", Some("#cloud-config\n"), desired)
            .await
            .expect("converge")
    }

    fn vm_state(host: &FakeHost, plan: &MachinePlan) -> Option<VmState> {
        host.state.lock().unwrap().vms.get(&plan.unit).copied()
    }

    // ------------------------------------------------------------------
    // Bring-up, one step per pass
    // ------------------------------------------------------------------

    /// First pass: everything on the host is prepared and the VMM unit is
    /// started, then the reconciler comes back: the socket takes a moment.
    #[tokio::test]
    async fn the_first_pass_prepares_the_host_and_starts_the_vmm() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        let o = pass(&h, &plan, &PowerState::PoweredOn).await;
        assert_eq!(o.phase, Phase::StartingVmm);
        let s = h.state.lock().unwrap();
        assert!(s.disks.contains(&plan.os_disk));
        assert!(s.seeds.contains_key(&plan.seed));
        assert_eq!(
            s.taps.get(&plan.nics[0].tap).map(String::as_str),
            Some("br0")
        );
        assert_eq!(s.units.get(&plan.unit), Some(&UnitState::Active));
        assert!(s.vms.is_empty(), "no VM until the API is up");
    }

    #[tokio::test]
    async fn the_second_pass_creates_and_boots_the_vm() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        let o = pass(&h, &plan, &PowerState::PoweredOn).await;
        assert_eq!(o.phase, Phase::Running);
        assert_eq!(vm_state(&h, &plan), Some(VmState::Running));
    }

    /// The strict fake refuses a second vm.create, so this proves converge
    /// never repeats one.
    #[tokio::test]
    async fn later_passes_change_nothing_on_a_running_guest() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        for _ in 0..4 {
            pass(&h, &plan, &PowerState::PoweredOn).await;
        }
        let calls = h.state.lock().unwrap().calls.clone();
        assert_eq!(
            calls.iter().filter(|c| *c == "vm_create").count(),
            1,
            "{calls:?}"
        );
        assert_eq!(
            calls.iter().filter(|c| *c == "vm_boot").count(),
            1,
            "{calls:?}"
        );
        assert_eq!(
            calls.iter().filter(|c| c.starts_with("start_unit")).count(),
            1,
            "{calls:?}"
        );
    }

    // ------------------------------------------------------------------
    // Provider restarts and upgrades (roadmap 09's restart test)
    // ------------------------------------------------------------------

    fn calls_matching(h: &FakeHost, prefix: &str) -> usize {
        h.state
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|c| c.starts_with(prefix))
            .count()
    }

    /// Upgrading the provider restarts its process, never a guest: a new
    /// process adopts a running guest without stopping, starting, creating
    /// or booting anything, and listens for its report again.
    #[tokio::test]
    async fn a_restarted_provider_adopts_a_running_guest_without_touching_it() {
        let plan = plan_for(&deferred_spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        pass(&h, &plan, &PowerState::PoweredOn).await;
        assert_eq!(vm_state(&h, &plan), Some(VmState::Running));

        h.restart_provider();
        let o = pass(&h, &plan, &PowerState::PoweredOn).await;

        assert_eq!(o.phase, Phase::Running);
        assert_eq!(vm_state(&h, &plan), Some(VmState::Running));
        for disturbing in ["stop_unit", "start_unit", "vm_create", "vm_boot"] {
            assert_eq!(
                calls_matching(&h, disturbing),
                0,
                "{disturbing} after restart"
            );
        }
        assert!(
            h.state.lock().unwrap().listening.contains_key(&plan.uid),
            "the report listener is back"
        );
    }

    /// Killed after starting the VMM's unit but before creating the VM: the
    /// next process creates and boots it once, and does not start the unit
    /// again (systemd refuses a second start of a loaded unit, and so does
    /// the fake).
    #[tokio::test]
    async fn a_restart_mid_provision_resumes_where_the_last_process_stopped() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        let o = pass(&h, &plan, &PowerState::PoweredOn).await;
        assert_eq!(o.phase, Phase::StartingVmm);

        h.restart_provider();
        let o = pass(&h, &plan, &PowerState::PoweredOn).await;

        assert_eq!(o.phase, Phase::Running);
        assert_eq!(calls_matching(&h, "start_unit"), 0);
        assert_eq!(calls_matching(&h, "vm_create"), 1);
        assert_eq!(calls_matching(&h, "vm_boot"), 1);
    }

    /// A guest whose VMM was stopped (a VMM upgrade restarts every guest
    /// this way) comes back on a fresh VMM. The stopped VMM left the vsock's
    /// host end behind; the fake refuses to bind over it, as Cloud
    /// Hypervisor does, so this fails unless converge clears it first.
    #[tokio::test]
    async fn a_guest_whose_vmm_was_stopped_boots_again_over_its_stale_vsock() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        pass(&h, &plan, &PowerState::PoweredOn).await;
        let vsock = plan.guest.vsock_socket.clone().unwrap();
        assert!(h.state.lock().unwrap().vsock_sockets.contains(&vsock));

        h.stop_unit(&plan.unit).await.unwrap();
        assert!(
            h.state.lock().unwrap().vsock_sockets.contains(&vsock),
            "a stopped VMM leaves its vsock socket"
        );
        let o = pass(&h, &plan, &PowerState::PoweredOn).await;
        assert_eq!(o.phase, Phase::StartingVmm);
        let o = pass(&h, &plan, &PowerState::PoweredOn).await;

        assert_eq!(o.phase, Phase::Running);
        assert_eq!(vm_state(&h, &plan), Some(VmState::Running));
    }

    /// A VM created on a fresh VMM but never booted (a boot that failed)
    /// is booted on a later pass, also over a stale vsock.
    #[tokio::test]
    async fn a_created_vm_boots_over_a_stale_vsock() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        h.vm_create(&plan).await.unwrap();
        let vsock = plan.guest.vsock_socket.clone().unwrap();
        h.state.lock().unwrap().vsock_sockets.insert(vsock);

        let o = pass(&h, &plan, &PowerState::PoweredOn).await;

        assert_eq!(o.phase, Phase::Running);
        assert_eq!(vm_state(&h, &plan), Some(VmState::Running));
    }

    // ------------------------------------------------------------------
    // A guest-initiated reboot (the Kairos installer's, at the end of a
    // Deferred install) recreates the vsock device under Landlock
    // ------------------------------------------------------------------

    async fn booted(plan: &MachinePlan) -> FakeHost {
        let h = host(plan);
        pass(&h, plan, &PowerState::PoweredOn).await;
        let o = pass(&h, plan, &PowerState::PoweredOn).await;
        assert_eq!(o.phase, Phase::Running);
        h
    }

    /// The VMM unlinks its vsock socket and binds it again, which Landlock
    /// allows only in a directory the VMM may write to: the fake refuses the
    /// unlink otherwise, and the VMM then exits as Cloud Hypervisor's does.
    #[tokio::test]
    async fn a_guest_initiated_reboot_keeps_the_vmm_running() {
        let plan = plan_for(&spec());
        let h = booted(&plan).await;

        h.guest_reboot(&plan).expect("the VMM survives the reboot");

        assert_eq!(vm_state(&h, &plan), Some(VmState::Running));
        assert_eq!(
            h.state.lock().unwrap().units.get(&plan.unit),
            Some(&UnitState::Active)
        );
    }

    /// A guest created before the vsock had a directory of its own: its VMM
    /// binds `<run>/vsock.sock`, cannot unlink it, and its ports land beside
    /// it, as an earlier provider created it.
    fn make_old_layout(h: &FakeHost, plan: &MachinePlan) -> std::path::PathBuf {
        let old = plan.run_dir.join("vsock.sock");
        let mut s = h.state.lock().unwrap();
        let new = plan.guest.vsock_socket.clone().unwrap();
        s.vsock_sockets.remove(&new);
        s.vsock_sockets.insert(old.clone());
        s.vm_vsocks.insert(plan.unit.clone(), (old.clone(), false));
        old
    }

    /// After an upgrade its listeners stay beside its socket, where its
    /// connections land, rather than moving to the new directory.
    #[tokio::test]
    async fn a_running_guest_on_the_old_vsock_path_keeps_its_listeners_beside_it() {
        let plan = attesting_plan();
        let h = booted(&plan).await;
        let old = make_old_layout(&h, &plan);
        h.restart_provider();

        let o = pass(&h, &plan, &PowerState::PoweredOn).await;

        assert_eq!(o.phase, Phase::Running);
        let s = h.state.lock().unwrap();
        let beside = |port: u32| plan.run_dir.join(format!("vsock.sock_{port}"));
        assert_eq!(
            s.listening.get(&plan.uid),
            Some(&beside(crate::report::REPORT_PORT))
        );
        assert_eq!(
            s.signer_sockets.get(&plan.uid),
            Some(&beside(crate::plan::ATTESTATION_PORT))
        );
        assert!(s.vsock_sockets.contains(&old));
    }

    /// Its next reboot still loses the VMM (it was created without the
    /// rule), and the provider brings it back on the new path, for good.
    #[tokio::test]
    async fn a_guest_on_the_old_vsock_path_comes_back_on_the_new_one_after_its_vmm_exits() {
        let plan = plan_for(&spec());
        let h = booted(&plan).await;
        make_old_layout(&h, &plan);

        assert!(h.guest_reboot(&plan).is_err(), "created without the rule");
        assert_eq!(
            h.state.lock().unwrap().units.get(&plan.unit),
            Some(&UnitState::Failed)
        );

        let mut phase = None;
        for _ in 0..4 {
            phase = converge(
                &h,
                &plan,
                "db-01",
                Some("#cloud-config\n"),
                &PowerState::PoweredOn,
            )
            .await
            .ok()
            .map(|o| o.phase);
        }

        assert_eq!(phase, Some(Phase::Running));
        let s = h.state.lock().unwrap();
        assert_eq!(
            s.vm_vsocks.get(&plan.unit),
            Some(&(plan.guest.vsock_socket.clone().unwrap(), true))
        );
        assert_eq!(s.listening.get(&plan.uid), Some(&plan.report_socket));
        drop(s);
        h.guest_reboot(&plan).expect("and now survives a reboot");
    }

    /// Killed mid-delete, after the unit and taps went but before the files
    /// did: the next process's teardown finishes the job and verifies it.
    #[tokio::test]
    async fn a_restart_mid_delete_finishes_the_teardown() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        pass(&h, &plan, &PowerState::PoweredOn).await;
        h.stop_unit(&plan.unit).await.unwrap();
        h.remove_taps(&plan).await.unwrap();

        h.restart_provider();
        teardown(&h, &plan).await.expect("teardown completes");

        let s = h.state.lock().unwrap();
        assert!(!s.units.contains_key(&plan.unit));
        assert!(s.taps.is_empty());
        assert!(!s.dirs.contains(&plan.machine_dir));
        assert!(!s.disks.contains(&plan.os_disk));
    }

    /// Killed after the teardown finished but before the finalizer was
    /// released: a second teardown of nothing succeeds, so the finalizer
    /// can go.
    #[tokio::test]
    async fn a_teardown_of_an_already_removed_machine_succeeds() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        pass(&h, &plan, &PowerState::PoweredOn).await;
        teardown(&h, &plan).await.unwrap();

        h.restart_provider();
        teardown(&h, &plan).await.expect("idempotent");
    }

    /// A VM that was created but not booted (a crash between the two calls)
    /// is booted, not created again.
    #[tokio::test]
    async fn a_created_but_unbooted_vm_is_booted() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        h.state
            .lock()
            .unwrap()
            .vms
            .insert(plan.unit.clone(), VmState::Created);
        assert_eq!(
            pass(&h, &plan, &PowerState::PoweredOn).await.phase,
            Phase::Running
        );
    }

    #[tokio::test]
    async fn addresses_come_from_the_neighbour_table() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        let o = pass(&h, &plan, &PowerState::PoweredOn).await;
        assert!(o.addresses.is_empty(), "nothing seen yet");
        h.state.lock().unwrap().neighbours.push((
            plan.nics[0].mac.clone(),
            "br0".into(),
            Ipv4Addr::new(192, 0, 2, 44),
        ));
        let o = pass(&h, &plan, &PowerState::PoweredOn).await;
        assert_eq!(o.addresses, vec![Ipv4Addr::new(192, 0, 2, 44)]);
    }

    // ------------------------------------------------------------------
    // The guest's own ARP on its tap (ADR-0179)
    // ------------------------------------------------------------------

    fn position(h: &FakeHost, prefix: &str) -> usize {
        let s = h.state.lock().unwrap();
        s.calls
            .iter()
            .position(|c| c.starts_with(prefix))
            .unwrap_or_else(|| panic!("{prefix} not called: {:?}", s.calls))
    }

    /// The tap is watched once it exists and before the VMM starts, so the
    /// ARP a guest sends while it takes its DHCP lease is heard.
    #[tokio::test]
    async fn the_address_watch_starts_after_the_taps_and_before_the_vmm() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        assert!(position(&h, "ensure_taps") < position(&h, "ensure_address_watch"));
        assert!(position(&h, "ensure_address_watch") < position(&h, "start_unit"));
        assert!(h.state.lock().unwrap().watching.contains(&plan.nics[0].tap));
    }

    /// A guest on a bridged class never talks to the host, so the neighbour
    /// table stays empty; the address it announces in its own ARP is enough.
    #[tokio::test]
    async fn a_guest_the_host_never_talked_to_gets_its_address_from_its_tap() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        pass(&h, &plan, &PowerState::PoweredOn).await;
        h.state.lock().unwrap().heard.insert(
            plan.nics[0].tap.clone(),
            vec![Ipv4Addr::new(198, 51, 100, 23)],
        );
        let o = pass(&h, &plan, &PowerState::PoweredOn).await;
        assert_eq!(o.addresses, vec![Ipv4Addr::new(198, 51, 100, 23)]);
        let st = build_status(None, &o, &plan, "ch-a", 1);
        assert_eq!(st.address_source, Some(ChAddressSource::Neighbour));
    }

    /// Both sources: the tap's addresses first, then the table's, once each.
    #[tokio::test]
    async fn the_tap_comes_before_the_neighbour_table_without_duplicates() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        pass(&h, &plan, &PowerState::PoweredOn).await;
        {
            let mut s = h.state.lock().unwrap();
            s.neighbours.push((
                plan.nics[0].mac.clone(),
                "br0".into(),
                Ipv4Addr::new(192, 0, 2, 44),
            ));
            s.neighbours.push((
                plan.nics[0].mac.clone(),
                "br0".into(),
                Ipv4Addr::new(198, 51, 100, 23),
            ));
            s.heard.insert(
                plan.nics[0].tap.clone(),
                vec![Ipv4Addr::new(198, 51, 100, 23)],
            );
        }
        let o = pass(&h, &plan, &PowerState::PoweredOn).await;
        assert_eq!(
            o.addresses,
            vec![
                Ipv4Addr::new(198, 51, 100, 23),
                Ipv4Addr::new(192, 0, 2, 44)
            ]
        );
    }

    /// A stopped machine is not watched, and what was heard is forgotten: a
    /// guest booted again may take another lease.
    #[tokio::test]
    async fn powering_off_stops_the_address_watch() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        pass(&h, &plan, &PowerState::PoweredOn).await;
        h.state.lock().unwrap().heard.insert(
            plan.nics[0].tap.clone(),
            vec![Ipv4Addr::new(198, 51, 100, 23)],
        );
        pass(&h, &plan, &PowerState::PoweredOff).await;
        let o = pass(&h, &plan, &PowerState::PoweredOff).await;
        assert_eq!(o.phase, Phase::Stopped);
        let s = h.state.lock().unwrap();
        assert!(!s.watching.contains(&plan.nics[0].tap));
        assert!(!s.heard.contains_key(&plan.nics[0].tap));
    }

    #[tokio::test]
    async fn teardown_stops_the_address_watch() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        teardown(&h, &plan).await.unwrap();
        assert!(!h.state.lock().unwrap().watching.contains(&plan.nics[0].tap));
    }

    /// A restarted provider watches the running guest's tap again.
    #[tokio::test]
    async fn a_restarted_provider_watches_the_tap_again() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        pass(&h, &plan, &PowerState::PoweredOn).await;
        h.restart_provider();
        assert!(!h.state.lock().unwrap().watching.contains(&plan.nics[0].tap));
        pass(&h, &plan, &PowerState::PoweredOn).await;
        assert!(h.state.lock().unwrap().watching.contains(&plan.nics[0].tap));
    }

    #[tokio::test]
    async fn without_user_data_no_seed_is_written() {
        let mut s = spec();
        s.user_data = None;
        let plan = plan_for(&s);
        let h = host(&plan);
        converge(&h, &plan, "db-01", None, &PowerState::PoweredOn)
            .await
            .unwrap();
        assert!(h.state.lock().unwrap().seeds.is_empty());
    }

    /// ADR-0114: a static machine with no user-data still gets a seed, and
    /// it carries the `network-config`.
    #[tokio::test]
    async fn a_static_machine_without_user_data_gets_a_seed_with_its_address() {
        let mut s = spec();
        s.user_data = None;
        s.nics[0].ipam.static_ = Some(banlieue_api::common::StaticIpamConfig {
            address: "192.0.2.10".into(),
            prefix: 24,
            gateway: None,
            nameservers: Vec::new(),
            domain: None,
        });
        let plan = plan_for(&s);
        let h = host(&plan);
        converge(&h, &plan, "db-01", None, &PowerState::PoweredOn)
            .await
            .unwrap();
        let seeds = &h.state.lock().unwrap().seeds;
        let iso = seeds.get(&plan.seed).expect("seed written");
        let needle = b"'192.0.2.10/24'";
        assert!(
            iso.windows(needle.len()).any(|w| w == needle),
            "address missing from the seed"
        );
    }

    // ------------------------------------------------------------------
    // Failures surface; they are not papered over
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn a_missing_image_is_an_error_naming_it() {
        let plan = plan_for(&spec());
        let h = FakeHost::new(&["br0"], &[]);
        let e = converge(&h, &plan, "db-01", None, &PowerState::PoweredOn)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("kairos.raw"), "{e}");
    }

    #[tokio::test]
    async fn a_missing_bridge_is_an_error() {
        let plan = plan_for(&spec());
        let h = FakeHost::new(&[], &[plan.image.as_path()]);
        let e = converge(&h, &plan, "db-01", None, &PowerState::PoweredOn)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("br0"), "{e}");
    }

    /// ADR-0061 Decision 5: an older VMM is refused before anything is
    /// created on it.
    #[tokio::test]
    async fn an_older_vmm_is_refused_before_create() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        h.state.lock().unwrap().vmm_version = "52.1.0".into();
        pass(&h, &plan, &PowerState::PoweredOn).await;
        let e = converge(&h, &plan, "db-01", None, &PowerState::PoweredOn)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("52.1.0"), "{e}");
        assert!(h.state.lock().unwrap().vms.is_empty());
    }

    /// A VMM that died is reported with systemd's reason, its unit is
    /// cleared, and the next pass (after the reconciler's backoff) starts it
    /// again. Reporting first is the point: a unit that fails at once must
    /// not become a silent restart loop.
    #[tokio::test]
    async fn a_failed_vmm_unit_is_reported_then_restarted() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        pass(&h, &plan, &PowerState::PoweredOn).await;
        h.fail_unit(&plan.unit, "exit-code, status 217");
        let e = converge(&h, &plan, "vm-a", None, &PowerState::PoweredOn)
            .await
            .unwrap_err();
        assert!(
            matches!(e, Error::VmmExited(ref d) if d.contains("217")),
            "{e}"
        );
        assert!(!h.state.lock().unwrap().units.contains_key(&plan.unit));
        let o = pass(&h, &plan, &PowerState::PoweredOn).await;
        assert_eq!(o.phase, Phase::StartingVmm);
        assert_eq!(
            h.state.lock().unwrap().units.get(&plan.unit),
            Some(&UnitState::Active)
        );
        assert_eq!(
            pass(&h, &plan, &PowerState::PoweredOn).await.phase,
            Phase::Running
        );
    }

    // ------------------------------------------------------------------
    // Power off
    // ------------------------------------------------------------------

    /// Off is graceful: the power button first, then the unit once the guest
    /// has shut down.
    #[tokio::test]
    async fn powering_off_presses_the_button_then_stops_the_unit() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        pass(&h, &plan, &PowerState::PoweredOn).await;
        let o = pass(&h, &plan, &PowerState::PoweredOff).await;
        assert_eq!(o.phase, Phase::Stopping);
        let o = pass(&h, &plan, &PowerState::PoweredOff).await;
        assert_eq!(o.phase, Phase::Stopped);
        assert!(!h.state.lock().unwrap().units.contains_key(&plan.unit));
        // The disk survives a power-off.
        assert!(h.state.lock().unwrap().disks.contains(&plan.os_disk));
    }

    #[tokio::test]
    async fn a_stopped_guest_is_started_again_when_desired_on() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        for d in [
            PowerState::PoweredOn,
            PowerState::PoweredOn,
            PowerState::PoweredOff,
            PowerState::PoweredOff,
        ] {
            pass(&h, &plan, &d).await;
        }
        assert_eq!(
            pass(&h, &plan, &PowerState::PoweredOn).await.phase,
            Phase::StartingVmm
        );
        assert_eq!(
            pass(&h, &plan, &PowerState::PoweredOn).await.phase,
            Phase::Running
        );
    }

    // ------------------------------------------------------------------
    // Port isolation (ADR-0144 Decision 3)
    // ------------------------------------------------------------------

    /// A plan whose one NIC is on an isolating class, on `br1`.
    fn isolating_plan() -> MachinePlan {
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
        plan_machine(UID, MACHINE_NAME, "ch-a", &s, &c, HOST_UID).unwrap()
    }

    fn isolating_host(plan: &MachinePlan) -> FakeHost {
        FakeHost::new(&["br1"], &[plan.image.as_path()])
    }

    #[tokio::test]
    async fn a_tap_on_an_isolating_class_is_isolated() {
        let plan = isolating_plan();
        let h = isolating_host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        assert!(h.state.lock().unwrap().isolated.contains(&plan.nics[0].tap));
    }

    #[tokio::test]
    async fn a_tap_on_a_plain_class_is_never_isolated() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        assert!(h.state.lock().unwrap().isolated.is_empty());
    }

    /// A tap that exists without isolation (left by an older provider, or
    /// cleared) is fixed on the next pass.
    #[tokio::test]
    async fn a_tap_that_lost_its_isolation_is_isolated_again_on_the_next_pass() {
        let plan = isolating_plan();
        let h = isolating_host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        h.state.lock().unwrap().isolated.clear();
        pass(&h, &plan, &PowerState::PoweredOn).await;
        assert!(h.state.lock().unwrap().isolated.contains(&plan.nics[0].tap));
    }

    /// Fail closed: when isolation cannot be set the machine does not start,
    /// and the error names the tap and the class.
    #[tokio::test]
    async fn a_machine_does_not_start_when_isolation_cannot_be_set() {
        let plan = isolating_plan();
        let h = isolating_host(&plan);
        h.state.lock().unwrap().isolate_fails = true;
        let err = converge(
            &h,
            &plan,
            "db-01",
            Some("#cloud-config\n"),
            &PowerState::PoweredOn,
        )
        .await
        .expect_err("must refuse");
        let msg = err.to_string();
        assert!(msg.contains(&plan.nics[0].tap), "{msg}");
        assert!(msg.contains("sandbox"), "{msg}");
        assert!(h.state.lock().unwrap().units.is_empty(), "no VMM started");
    }

    /// The real kernel refuses isolation on an interface that is not a bridge
    /// port; the fake must too.
    #[tokio::test]
    async fn the_fake_refuses_to_isolate_a_tap_that_is_not_on_a_bridge() {
        let h = FakeHost::new(&["br1"], &[]);
        let err = h.isolate_unenslaved("bchnotaport0").expect_err("refused");
        assert!(err.to_string().contains("not a bridge port"), "{err}");
    }

    // ------------------------------------------------------------------
    // Teardown
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn teardown_removes_unit_taps_and_files_and_is_idempotent() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        pass(&h, &plan, &PowerState::PoweredOn).await;
        teardown(&h, &plan).await.unwrap();
        {
            let s = h.state.lock().unwrap();
            assert!(s.units.is_empty() && s.taps.is_empty() && s.disks.is_empty());
        }
        assert!(!h.files_exist(&plan).await);
        teardown(&h, &plan).await.unwrap();
    }

    /// The unit goes first: removing files under a running VMM gives the
    /// guest I/O errors rather than a stop.
    #[tokio::test]
    async fn teardown_stops_the_unit_before_touching_files() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        h.state.lock().unwrap().calls.clear();
        teardown(&h, &plan).await.unwrap();
        let calls = h.state.lock().unwrap().calls.clone();
        let stop = calls
            .iter()
            .position(|c| c.starts_with("stop_unit"))
            .unwrap();
        let files = calls.iter().position(|c| c == "remove_files").unwrap();
        assert!(stop < files, "{calls:?}");
    }

    // ------------------------------------------------------------------
    // Status
    // ------------------------------------------------------------------

    fn observed(phase: Phase, addresses: Vec<Ipv4Addr>) -> Observed {
        Observed {
            phase,
            addresses,
            ..Observed::default()
        }
    }

    #[test]
    fn a_running_guest_is_provisioned_and_ready() {
        let plan = plan_for(&spec());
        let st = build_status(None, &observed(Phase::Running, vec![]), &plan, "ch-a", 3);
        assert_eq!(st.initialization.provisioned, Some(true));
        assert_eq!(st.observed_power_state, Some(PowerState::PoweredOn));
        assert_eq!(st.host_uid, Some(HOST_UID));
        assert_eq!(st.failure_domain.as_deref(), Some("ch-a"));
        assert_eq!(st.observed_generation, Some(3));
        let ready = st.conditions.iter().find(|c| c.type_ == "Ready").unwrap();
        assert_eq!(ready.status, "True");
    }

    #[test]
    fn a_starting_guest_is_not_ready_and_says_why() {
        let plan = plan_for(&spec());
        let st = build_status(
            None,
            &observed(Phase::StartingVmm, vec![]),
            &plan,
            "ch-a",
            1,
        );
        assert_ne!(st.initialization.provisioned, Some(true));
        let ready = st.conditions.iter().find(|c| c.type_ == "Ready").unwrap();
        assert_eq!(ready.status, "False");
        assert_eq!(ready.reason, "StartingVmm");
    }

    #[test]
    fn addresses_are_published_as_internal_ips_from_the_neighbour_table() {
        let plan = plan_for(&spec());
        let st = build_status(
            None,
            &observed(Phase::Running, vec![Ipv4Addr::new(192, 0, 2, 44)]),
            &plan,
            "ch-a",
            1,
        );
        assert_eq!(st.addresses.len(), 1);
        assert_eq!(st.addresses[0].address, "192.0.2.44");
        assert_eq!(st.address_source, Some(ChAddressSource::Neighbour));
    }

    fn static_nic_spec() -> CloudHypervisorMachineSpec {
        let mut s = spec();
        s.nics[0].ipam.static_ = Some(banlieue_api::common::StaticIpamConfig {
            address: "192.0.2.10".into(),
            prefix: 24,
            gateway: None,
            nameservers: Vec::new(),
            domain: None,
        });
        s
    }

    /// ADR-0114, amendment 2026-11-06: a running static guest the neighbour
    /// table has not seen reports its declared address, labelled `Static`.
    #[test]
    fn a_running_static_guest_nothing_observed_reports_its_declared_address() {
        let plan = plan_for(&static_nic_spec());
        let st = build_status(None, &observed(Phase::Running, vec![]), &plan, "ch-a", 1);
        let addrs: Vec<&str> = st.addresses.iter().map(|a| a.address.as_str()).collect();
        assert_eq!(addrs, ["192.0.2.10"]);
        assert_eq!(st.address_source, Some(ChAddressSource::Static));
    }

    /// Decision 1: an observed address replaces the declared one.
    #[test]
    fn a_neighbour_observation_replaces_the_declared_address() {
        let plan = plan_for(&static_nic_spec());
        let declared = build_status(None, &observed(Phase::Running, vec![]), &plan, "ch-a", 1);
        let seen = build_status(
            Some(&declared),
            &observed(Phase::Running, vec![Ipv4Addr::new(192, 0, 2, 44)]),
            &plan,
            "ch-a",
            1,
        );
        assert_eq!(seen.addresses[0].address, "192.0.2.44");
        assert_eq!(seen.address_source, Some(ChAddressSource::Neighbour));
    }

    /// Decision 2: a stopped static guest reports nothing, and a DHCP guest
    /// declares nothing.
    #[test]
    fn a_stopped_or_dhcp_guest_declares_no_address() {
        let stopped = build_status(
            None,
            &observed(Phase::Stopped, vec![]),
            &plan_for(&static_nic_spec()),
            "ch-a",
            1,
        );
        assert!(stopped.addresses.is_empty());
        let dhcp = build_status(
            None,
            &observed(Phase::Running, vec![]),
            &plan_for(&spec()),
            "ch-a",
            1,
        );
        assert!(dhcp.addresses.is_empty());
        assert!(dhcp.address_source.is_none());
    }

    /// A reconcile that has not seen addresses yet must not wipe ones a
    /// previous pass published: the neighbour cache expires quickly.
    #[test]
    fn known_addresses_are_kept_while_the_guest_runs() {
        let plan = plan_for(&spec());
        let before = build_status(
            None,
            &observed(Phase::Running, vec![Ipv4Addr::new(192, 0, 2, 44)]),
            &plan,
            "ch-a",
            1,
        );
        let after = build_status(
            Some(&before),
            &observed(Phase::Running, vec![]),
            &plan,
            "ch-a",
            1,
        );
        assert_eq!(after.addresses, before.addresses);
        let stopped = build_status(
            Some(&before),
            &observed(Phase::Stopped, vec![]),
            &plan,
            "ch-a",
            1,
        );
        assert!(
            stopped.addresses.is_empty(),
            "a stopped guest has no address"
        );
    }

    #[test]
    fn failure_status_keeps_the_host_uid_and_reports_the_error() {
        let previous = CloudHypervisorMachineStatus {
            host_uid: Some(HOST_UID),
            ..Default::default()
        };
        let st = failure_status(Some(&previous), "bridge br0 not found", "HostError", 2);
        assert_eq!(st.host_uid, Some(HOST_UID));
        let ready = st.conditions.iter().find(|c| c.type_ == "Ready").unwrap();
        assert_eq!(ready.status, "False");
        assert_eq!(ready.reason, "HostError");
        assert!(ready.message.contains("br0"));
    }

    // ------------------------------------------------------------------
    // vTPM (ADR-0065 Decisions 1–2)
    // ------------------------------------------------------------------

    /// The state is cleared for a fresh manufacture exactly once, just
    /// before the manufacture unit starts, never while it runs (found live:
    /// a pass during `swtpm_setup` deleted the directory under it).
    #[tokio::test]
    async fn tpm_state_is_reset_only_when_manufacture_starts() {
        let plan = tpm_plan();
        let h = host(&plan);
        for _ in 0..3 {
            tpm_pass(&h, &plan).await.unwrap();
        }
        let calls = h.state.lock().unwrap().calls.clone();
        assert_eq!(
            calls.iter().filter(|c| *c == "reset_tpm_state").count(),
            1,
            "{calls:?}"
        );
        let reset = calls.iter().position(|c| c == "reset_tpm_state").unwrap();
        let start = calls
            .iter()
            .position(|c| c.starts_with("start_unit banlieue-swtpm-setup@"))
            .unwrap();
        assert!(reset < start, "{calls:?}");
    }

    /// Manufacture first, as its own unit; no swtpm and no VMM until the
    /// TPM exists.
    #[tokio::test]
    async fn a_vtpm_is_manufactured_before_anything_starts() {
        let plan = tpm_plan();
        let t = plan.tpm.clone().unwrap();
        let h = host(&plan);
        let o = tpm_pass(&h, &plan).await.unwrap();
        assert_eq!(o.phase, Phase::StartingTpm);
        {
            let s = h.state.lock().unwrap();
            assert!(s.units.contains_key(&t.setup_unit));
            assert!(!s.units.contains_key(&t.unit));
            assert!(!s.units.contains_key(&plan.unit));
        }
        // Still manufacturing: nothing more starts, nothing restarts.
        let o = tpm_pass(&h, &plan).await.unwrap();
        assert_eq!(o.phase, Phase::StartingTpm);
    }

    /// After manufacture: state handed to the guest, swtpm started, and
    /// the VMM only once swtpm is up. The VM boots with the TPM, and the
    /// host-minted EK certificate is observed.
    #[tokio::test]
    async fn after_manufacture_swtpm_then_the_vmm_start_and_the_ek_is_observed() {
        let plan = tpm_plan();
        let t = plan.tpm.clone().unwrap();
        let h = host(&plan);
        tpm_pass(&h, &plan).await.unwrap();
        h.finish_tpm_setup(&plan);

        let o = tpm_pass(&h, &plan).await.unwrap();
        assert_eq!(o.phase, Phase::StartingTpm);
        {
            let s = h.state.lock().unwrap();
            assert!(s.adopted.contains(&plan.uid));
            assert_eq!(s.units.get(&t.unit), Some(&UnitState::Active));
            assert!(!s.units.contains_key(&plan.unit));
        }
        let o = tpm_pass(&h, &plan).await.unwrap();
        assert_eq!(o.phase, Phase::StartingVmm);
        let o = tpm_pass(&h, &plan).await.unwrap();
        assert_eq!(o.phase, Phase::Running);
        assert_eq!(o.ek_certificates, vec![format!("ek-of-{UID}")]);
        let calls = h.state.lock().unwrap().calls.clone();
        assert_eq!(
            calls.iter().filter(|c| c.contains(&t.setup_unit)).count(),
            1,
            "manufactured exactly once: {calls:?}"
        );
    }

    /// The EK files appear before `swtpm_setup` saves the final state and
    /// exits. Found live (roadmap 17 phase G, 2026-10-09): a pass in that
    /// window adopted the half-written state and started swtpm; setup then
    /// replaced the state file as the provider's user, which the guest's
    /// swtpm could not read, so the TPM entered failure mode and the VM
    /// never booted. Nothing is adopted or started while setup still runs.
    #[tokio::test]
    async fn swtpm_waits_for_the_manufacture_unit_to_finish() {
        let plan = tpm_plan();
        let t = plan.tpm.clone().unwrap();
        let h = host(&plan);
        tpm_pass(&h, &plan).await.unwrap();
        h.write_ek_files_during_setup(&plan);

        for _ in 0..3 {
            let o = tpm_pass(&h, &plan).await.unwrap();
            assert_eq!(o.phase, Phase::StartingTpm);
        }
        {
            let s = h.state.lock().unwrap();
            assert!(!s.adopted.contains(&plan.uid), "{:?}", s.calls);
            assert!(!s.units.contains_key(&t.unit), "{:?}", s.calls);
        }

        h.finish_tpm_setup(&plan);
        tpm_pass(&h, &plan).await.unwrap();
        let s = h.state.lock().unwrap();
        assert!(s.adopted.contains(&plan.uid));
        assert_eq!(s.units.get(&t.unit), Some(&UnitState::Active));
    }

    /// A failed manufacture is a host problem (found live: a wrong group),
    /// not a transient one. It stays failed and is reported on every pass,
    /// instead of being cleared and retried every few seconds, which made
    /// the status flip between the error and `StartingTpm`.
    #[tokio::test]
    async fn a_failed_manufacture_stays_failed_and_reported() {
        let plan = tpm_plan();
        let t = plan.tpm.clone().unwrap();
        let h = host(&plan);
        tpm_pass(&h, &plan).await.unwrap();
        h.fail_unit(&t.setup_unit, "exit-code, status=1");
        for _ in 0..3 {
            let e = tpm_pass(&h, &plan).await.unwrap_err();
            assert!(e.to_string().contains("status=1"), "{e}");
            assert!(
                e.to_string().contains("reset-failed"),
                "says how to retry: {e}"
            );
        }
        let s = h.state.lock().unwrap();
        assert_eq!(s.units.get(&t.setup_unit), Some(&UnitState::Failed));
        assert_eq!(
            s.calls
                .iter()
                .filter(|c| c.contains(&format!("start_unit {}", t.setup_unit)))
                .count(),
            1,
            "not restarted"
        );
        assert!(!s.units.contains_key(&plan.unit));
    }

    // ------------------------------------------- vTPM uid upgrade (ADR-0195)

    /// A guest brought up to `Running`, then its swtpm marked as one from
    /// before ADR-0195: the VMM keeps its connection to the old socket.
    async fn running_on_a_legacy_vtpm(h: &FakeHost, plan: &MachinePlan) {
        tpm_pass(h, plan).await.unwrap();
        h.finish_tpm_setup(plan);
        for _ in 0..3 {
            tpm_pass(h, plan).await.unwrap();
        }
        let unit = plan.tpm.as_ref().unwrap().unit.clone();
        h.state.lock().unwrap().legacy_tpms.insert(unit);
    }

    /// A host config without a vTPM range (install not re-run) refuses the
    /// vTPM before anything is manufactured or started: never as the
    /// guest's uid (ADR-0195 Decision 4).
    #[tokio::test]
    async fn a_vtpm_is_refused_when_the_host_config_has_no_vtpm_range() {
        let mut s = spec();
        s.tpm_enabled = true;
        let mut c = with_tpm(config());
        c.guests.tpm_uid_base = None;
        let plan = plan_machine(UID, MACHINE_NAME, "ch-a", &s, &c, HOST_UID).unwrap();
        let h = host(&plan);
        let e = tpm_pass(&h, &plan).await.unwrap_err();
        assert!(e.to_string().contains("tpm_uid_base"), "{e}");
        let st = h.state.lock().unwrap();
        assert!(st.units.is_empty(), "nothing started: {:?}", st.units);
        assert!(
            !st.calls.iter().any(|c| c.starts_with("start_unit")),
            "{:?}",
            st.calls
        );
    }

    /// While its VMM runs, a guest on a vTPM from before the upgrade keeps
    /// it: the VMM holds the only connection, and restarting swtpm under it
    /// would take the TPM away from a running guest.
    #[tokio::test]
    async fn a_legacy_vtpm_under_a_running_vmm_is_left_alone() {
        let plan = tpm_plan();
        let t = plan.tpm.clone().unwrap();
        let h = host(&plan);
        running_on_a_legacy_vtpm(&h, &plan).await;
        let before = h.state.lock().unwrap().calls.len();
        let o = tpm_pass(&h, &plan).await.unwrap();
        assert_eq!(o.phase, Phase::Running);
        let st = h.state.lock().unwrap();
        let calls = &st.calls[before..];
        assert!(
            !calls.iter().any(|c| c.contains(&t.unit)),
            "swtpm untouched: {calls:?}"
        );
        assert!(st.legacy_tpms.contains(&t.unit));
    }

    /// With its VMM down, a legacy vTPM is stopped, its state handed to the
    /// vTPM uid, and swtpm started under the new template; only then is
    /// the VMM started, against the new socket.
    #[tokio::test]
    async fn a_legacy_vtpm_moves_to_its_own_uid_when_the_vmm_is_down() {
        let plan = tpm_plan();
        let t = plan.tpm.clone().unwrap();
        let h = host(&plan);
        running_on_a_legacy_vtpm(&h, &plan).await;
        {
            let mut st = h.state.lock().unwrap();
            st.units.remove(&plan.unit);
            st.vms.remove(&plan.unit);
            st.adopted.clear();
        }
        let before = h.state.lock().unwrap().calls.len();
        let o = tpm_pass(&h, &plan).await.unwrap();
        assert_eq!(o.phase, Phase::StartingTpm);
        {
            let st = h.state.lock().unwrap();
            let calls = &st.calls[before..];
            let stop = calls
                .iter()
                .position(|c| c == &format!("stop_unit {}", t.unit));
            let adopt = calls.iter().position(|c| c == "adopt_tpm_state");
            let start = calls
                .iter()
                .position(|c| c.starts_with("start_unit") && c.contains(&t.unit));
            assert!(
                stop.is_some() && adopt.is_some() && start.is_some(),
                "{calls:?}"
            );
            assert!(
                stop < adopt && adopt < start,
                "stop, adopt, start: {calls:?}"
            );
            assert!(!st.legacy_tpms.contains(&t.unit));
            assert!(st.adopted.contains(&plan.uid));
            assert!(!st.units.contains_key(&plan.unit), "the VMM waits");
        }
        let o = tpm_pass(&h, &plan).await.unwrap();
        assert_eq!(o.phase, Phase::StartingVmm);
        let o = tpm_pass(&h, &plan).await.unwrap();
        assert_eq!(o.phase, Phase::Running);
    }

    /// A swtpm that died is restarted before the VMM is trusted again.
    #[tokio::test]
    async fn a_failed_swtpm_is_reported_and_the_vmm_is_not_started() {
        let plan = tpm_plan();
        let t = plan.tpm.clone().unwrap();
        let h = host(&plan);
        tpm_pass(&h, &plan).await.unwrap();
        h.finish_tpm_setup(&plan);
        tpm_pass(&h, &plan).await.unwrap();
        h.fail_unit(&t.unit, "signal, status=9/KILL");
        assert!(tpm_pass(&h, &plan).await.is_err());
        assert!(!h.state.lock().unwrap().units.contains_key(&plan.unit));
    }

    /// Teardown stops swtpm and any manufacture with the VMM.
    #[tokio::test]
    async fn teardown_stops_the_tpm_units_too() {
        let plan = tpm_plan();
        let t = plan.tpm.clone().unwrap();
        let h = host(&plan);
        tpm_pass(&h, &plan).await.unwrap();
        h.finish_tpm_setup(&plan);
        for _ in 0..3 {
            tpm_pass(&h, &plan).await.unwrap();
        }
        teardown(&h, &plan).await.unwrap();
        let s = h.state.lock().unwrap();
        assert!(!s.units.contains_key(&t.unit));
        assert!(!s.units.contains_key(&t.setup_unit));
        assert!(!s.units.contains_key(&plan.unit));
    }

    // ------------------------------------------------------------------
    // Lost vTPM state (ADR-0065 amendment 2026-11-25)
    // ------------------------------------------------------------------

    /// A guest brought all the way up with its vTPM, then its TPM state
    /// directory deleted and its units stopped by another machine's
    /// teardown (the uid-reuse bug fixed in v0.6.0).
    async fn running_then_tpm_state_lost(h: &FakeHost, plan: &MachinePlan) {
        tpm_pass(h, plan).await.unwrap();
        h.finish_tpm_setup(plan);
        for _ in 0..3 {
            tpm_pass(h, plan).await.unwrap();
        }
        h.lose_tpm_state(plan);
    }

    /// Found live: the host still had this machine's EK files, but not its
    /// TPM state, so every pass failed adopting it with a generic host error
    /// and retried every few seconds, forever. The pass now says the state
    /// is lost, and neither re-manufactures nor adopts nor starts anything.
    #[tokio::test]
    async fn a_manufactured_tpm_whose_state_is_gone_is_lost_not_remanufactured() {
        let plan = tpm_plan();
        let t = plan.tpm.clone().unwrap();
        let h = host(&plan);
        running_then_tpm_state_lost(&h, &plan).await;
        h.state.lock().unwrap().calls.clear();

        let e = tpm_pass(&h, &plan).await.unwrap_err();
        assert!(matches!(e, Error::TpmStateLost(_)), "{e}");

        let s = h.state.lock().unwrap();
        assert!(
            !s.calls.iter().any(|c| c == "reset_tpm_state"
                || c == "adopt_tpm_state"
                || c.starts_with("start_unit")),
            "nothing is re-manufactured, adopted or started: {:?}",
            s.calls
        );
        assert!(!s.units.contains_key(&t.unit));
        assert!(!s.units.contains_key(&plan.unit));
    }

    /// The check the reconciler makes before converging: a TPM whose EK is
    /// recorded in status, or whose EK files the host holds, and whose state
    /// is gone, is lost. A fresh TPM is never manufactured in its place: that
    /// would change the attested identity under the same machine.
    #[tokio::test]
    async fn the_tpm_state_is_lost_when_the_ek_is_recorded_but_the_state_is_gone() {
        let plan = tpm_plan();
        let h = host(&plan);
        let e = check_tpm_state(&h, &plan, true).await.unwrap_err();
        assert!(matches!(e, Error::TpmStateLost(_)), "{e}");
        let message = e.to_string();
        assert!(message.contains("cannot be recovered"), "{message}");
        assert!(message.contains("delete and recreate"), "{message}");
    }

    /// The host's EK files alone mark manufacture, even when status never
    /// recorded the EK (the guest never reached `Running`).
    #[tokio::test]
    async fn the_tpm_state_is_lost_when_the_host_holds_the_ek_but_not_the_state() {
        let plan = tpm_plan();
        let h = host(&plan);
        h.finish_tpm_setup(&plan);
        h.lose_tpm_state(&plan);
        assert!(matches!(
            check_tpm_state(&h, &plan, false).await,
            Err(Error::TpmStateLost(_))
        ));
    }

    /// A new machine has no state yet and no EK anywhere: it is manufactured
    /// as usual. A machine whose state is there, or that has no vTPM, passes.
    #[tokio::test]
    async fn the_tpm_state_check_passes_a_new_a_healthy_and_a_tpm_less_machine() {
        let plan = tpm_plan();
        let h = host(&plan);
        check_tpm_state(&h, &plan, false).await.unwrap();

        tpm_pass(&h, &plan).await.unwrap();
        h.finish_tpm_setup(&plan);
        check_tpm_state(&h, &plan, true).await.unwrap();

        let plain = plan_for(&spec());
        check_tpm_state(&host(&plain), &plain, true).await.unwrap();
    }

    /// Deleting a machine whose TPM state is gone still tears it down
    /// cleanly: absent is success.
    #[tokio::test]
    async fn teardown_succeeds_when_the_tpm_state_is_already_gone() {
        let plan = tpm_plan();
        let h = host(&plan);
        running_then_tpm_state_lost(&h, &plan).await;
        teardown(&h, &plan).await.unwrap();
        assert!(!h.files_exist(&plan).await);
    }

    fn lost_previous() -> CloudHypervisorMachineStatus {
        CloudHypervisorMachineStatus {
            host_uid: Some(HOST_UID),
            observed_power_state: Some(PowerState::PoweredOn),
            tpm_attached: Some(true),
            tpm_endorsement_certificates: vec!["pem".into()],
            addresses: vec![banlieue_api::common::MachineAddress {
                address_type: banlieue_api::common::MachineAddressType::InternalIP,
                address: "192.0.2.10".into(),
            }],
            address_source: Some(ChAddressSource::Neighbour),
            ..Default::default()
        }
    }

    /// The status of a lost machine: `Ready=False, TpmStateLost` with the
    /// actionable message, and no stale `PoweredOn` or `tpmAttached` left
    /// from before. The recorded EK stays, as the record of the identity
    /// that was lost.
    #[test]
    fn a_lost_tpm_reports_its_reason_and_corrects_the_stale_status() {
        let e = Error::TpmStateLost("/var/lib/banlieue/tpm/2000000".into());
        let st = tpm_state_lost_status(Some(&lost_previous()), &e.to_string(), false, 3);
        let ready = st.conditions.iter().find(|c| c.type_ == "Ready").unwrap();
        assert_eq!(ready.status, "False");
        assert_eq!(ready.reason, REASON_TPM_STATE_LOST);
        assert!(ready.message.contains("delete and recreate"));
        assert_eq!(st.observed_power_state, Some(PowerState::PoweredOff));
        assert_eq!(st.tpm_attached, Some(false));
        assert_eq!(st.initialization.provisioned, Some(false));
        assert!(st.addresses.is_empty(), "a stopped guest has no address");
        assert_eq!(st.address_source, None);
        assert_eq!(st.tpm_endorsement_certificates, vec!["pem".to_string()]);
        assert_eq!(st.host_uid, Some(HOST_UID));
        assert_eq!(st.observed_generation, Some(3));
    }

    /// A VMM still running (its state deleted under it) is reported as it
    /// is, and keeps its addresses: the provider does not stop it, it only
    /// never starts it again.
    #[test]
    fn a_lost_tpm_under_a_running_vmm_still_reports_it_powered_on() {
        let st = tpm_state_lost_status(Some(&lost_previous()), "lost", true, 3);
        assert_eq!(st.observed_power_state, Some(PowerState::PoweredOn));
        assert_eq!(st.tpm_attached, Some(false));
        assert_eq!(st.addresses.len(), 1);
    }

    #[tokio::test]
    async fn status_publishes_the_tpm_and_its_ek() {
        let plan = tpm_plan();
        let o = Observed {
            phase: Phase::Running,
            addresses: vec![],
            ek_certificates: vec!["pem".into()],
            ..Observed::default()
        };
        let st = build_status(None, &o, &plan, "ch-a", 1);
        assert_eq!(st.tpm_attached, Some(true));
        assert_eq!(st.tpm_endorsement_certificates, vec!["pem".to_string()]);
        let plain = build_status(None, &o, &plan_for(&spec()), "ch-a", 1);
        assert_eq!(plain.tpm_attached, Some(false));
    }

    // ------------------------------------------------------------------
    // Deferred install and the guest's report (ADR-0065 Decisions 3–5)
    // ------------------------------------------------------------------

    fn deferred_spec() -> CloudHypervisorMachineSpec {
        let mut s = spec();
        s.boot_source = ChBootSource {
            kind: ChBootSourceKind::InstallMedia,
            image: "installer.iso".into(),
        };
        s
    }

    fn guest_ready(
        st: &banlieue_api::infrastructure::CloudHypervisorMachineStatus,
    ) -> Option<(String, String)> {
        st.conditions
            .iter()
            .find(|c| c.type_ == "GuestReady")
            .map(|c| (c.status.clone(), c.reason.clone()))
    }

    /// The installer is staged before the VMM starts, and the report
    /// listener is up before the VM exists, so a guest's first report is
    /// never lost.
    #[tokio::test]
    async fn the_report_listener_starts_before_the_vm() {
        let plan = plan_for(&deferred_spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        {
            let s = h.state.lock().unwrap();
            assert!(s.disks.contains(&plan.os_disk), "empty OS disk created");
            assert!(
                s.installers.contains(&plan.install_media),
                "the installer is staged in the machine directory before the VMM starts"
            );
        }
        pass(&h, &plan, &PowerState::PoweredOn).await;
        let s = h.state.lock().unwrap();
        assert_eq!(s.listening.get(&plan.uid), Some(&plan.report_socket));
        let at = |prefix: &str| s.calls.iter().position(|c| c.starts_with(prefix));
        let listener = at("ensure_report_listener").expect("listener started");
        assert!(
            listener < at("vm_create").expect("vm created"),
            "{:?}",
            s.calls
        );
    }

    /// A Deferred machine whose installer is not in the cache fails before
    /// anything starts, naming the image.
    #[tokio::test]
    async fn a_missing_installer_fails_before_the_vmm_starts() {
        let plan = plan_for(&deferred_spec());
        let h = host(&plan);
        h.state.lock().unwrap().images.clear();
        let err = converge(&h, &plan, "db-01", None, &PowerState::PoweredOn)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("installer.iso"), "{err}");
        assert!(!h.state.lock().unwrap().units.contains_key(&plan.unit));
    }

    /// Installing: GuestReady is published and False; the installer is
    /// attached. Once the installed system reports, the installer is
    /// hot-unplugged in the same pass, and only then is GuestReady True.
    #[tokio::test]
    async fn the_installer_is_ejected_when_the_installed_system_reports() {
        let plan = plan_for(&deferred_spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        let o = pass(&h, &plan, &PowerState::PoweredOn).await;
        assert_eq!(o.phase, Phase::Running);
        assert!(!o.guest_installed);
        assert_eq!(o.install_media_detached, Some(false));
        let st = build_status(None, &o, &plan, "ch-a", 1);
        assert_eq!(
            guest_ready(&st),
            Some(("False".into(), "GuestNotAnnounced".into()))
        );
        assert_eq!(st.install_media_detached, Some(false));

        h.guest_reports_installed(&plan);
        let o = pass(&h, &plan, &PowerState::PoweredOn).await;
        assert!(o.guest_installed);
        assert_eq!(o.install_media_detached, Some(true));
        assert_eq!(
            h.state.lock().unwrap().removed_devices,
            vec![(plan.unit.clone(), crate::plan::DISK_ID_INSTALL.to_string())]
        );
        let st = build_status(Some(&st), &o, &plan, "ch-a", 1);
        assert_eq!(st.guest_installed, Some(true));
        assert_eq!(st.install_media_detached, Some(true));
        assert_eq!(
            guest_ready(&st),
            Some(("True".into(), "GuestAnnounced".into()))
        );
    }

    /// After the eject the reconciler plans without the installer; nothing
    /// is removed twice, and the sticky status survives a pass that no
    /// longer sees an installer at all.
    #[tokio::test]
    async fn after_the_eject_the_installer_stays_out_and_status_stays_sticky() {
        let plan = plan_for(&deferred_spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        pass(&h, &plan, &PowerState::PoweredOn).await;
        h.guest_reports_installed(&plan);
        let o = pass(&h, &plan, &PowerState::PoweredOn).await;
        let st = build_status(None, &o, &plan, "ch-a", 1);

        let detached = plan.clone().without_install_media();
        let o = pass(&h, &detached, &PowerState::PoweredOn).await;
        assert_eq!(o.install_media_detached, None);
        let st = build_status(Some(&st), &o, &detached, "ch-a", 1);
        assert_eq!(st.install_media_detached, Some(true));
        assert_eq!(st.guest_installed, Some(true));
        assert_eq!(h.state.lock().unwrap().removed_devices.len(), 1);
        assert!(
            !h.state
                .lock()
                .unwrap()
                .installers
                .contains(&plan.install_media),
            "the ejected installer's copy is deleted"
        );
    }

    /// A tpmEnabled Deferred guest is GuestReady only with its EK published.
    #[tokio::test]
    async fn a_tpm_guest_is_not_ready_without_its_ek() {
        let mut s = deferred_spec();
        s.tpm_enabled = true;
        let plan =
            plan_machine(UID, MACHINE_NAME, "ch-a", &s, &with_tpm(config()), HOST_UID).unwrap();
        let o = Observed {
            phase: Phase::Running,
            guest_installed: true,
            install_media_detached: Some(true),
            ..Observed::default()
        };
        let st = build_status(None, &o, &plan, "ch-a", 1);
        assert_eq!(
            guest_ready(&st),
            Some(("False".into(), "TpmEndorsementPending".into()))
        );
    }

    /// An Immediate image has no reason to report: GuestReady is not
    /// published, so a pool says the signal is absent instead of waiting
    /// for it forever (ADR-0046 Decision 3).
    #[tokio::test]
    async fn an_immediate_image_that_never_reports_publishes_no_guest_ready() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        let o = pass(&h, &plan, &PowerState::PoweredOn).await;
        let st = build_status(None, &o, &plan, "ch-a", 1);
        assert!(guest_ready(&st).is_none());
        assert_eq!(st.install_media_detached, None);
    }

    #[tokio::test]
    async fn teardown_stops_listening() {
        let plan = plan_for(&deferred_spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        teardown(&h, &plan).await.unwrap();
        assert!(!h.state.lock().unwrap().listening.contains_key(&plan.uid));
    }

    // ------------------------------------------------------------------
    // First-boot sealing readback (ADR-0088 Decision 5, ADR-0112)
    // ------------------------------------------------------------------

    /// A `tpmEnabled` machine booting an `Immediate` image that seals itself.
    fn sealing_plan() -> MachinePlan {
        let mut s = spec();
        s.tpm_enabled = true;
        s.first_boot_sealing = Some(banlieue_api::common::FirstBootSealing::default());
        plan_machine(UID, MACHINE_NAME, "ch-a", &s, &with_tpm(config()), HOST_UID).unwrap()
    }

    /// A previous status whose `Ready` turned True at `second`.
    fn ready_since(second: i64) -> banlieue_api::infrastructure::CloudHypervisorMachineStatus {
        let mut st = banlieue_api::infrastructure::CloudHypervisorMachineStatus::default();
        st.conditions
            .push(k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition {
                type_: "Ready".into(),
                status: "True".into(),
                reason: "GuestRunning".into(),
                message: String::new(),
                last_transition_time: k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                    k8s_openapi::jiff::Timestamp::from_second(second).unwrap(),
                ),
                observed_generation: Some(1),
            });
        st
    }

    fn running(installed: bool, sealed: &[&str], now: i64) -> Observed {
        Observed {
            phase: Phase::Running,
            ek_certificates: vec!["pem".into()],
            guest_installed: installed,
            sealed: sealed.iter().map(|p| (*p).to_string()).collect(),
            now: k8s_openapi::jiff::Timestamp::from_second(now).unwrap(),
            ..Observed::default()
        }
    }

    /// Announced but not sealed is not ready; sealed and announced is.
    #[test]
    fn a_sealing_guest_is_unverified_until_it_reports_its_partitions() {
        let plan = sealing_plan();
        let st = build_status(
            Some(&ready_since(1_000)),
            &running(true, &[], 1_010),
            &plan,
            "ch-a",
            1,
        );
        assert_eq!(
            guest_ready(&st),
            Some(("False".into(), "FirstBootSealingUnverified".into()))
        );
        let st = build_status(
            Some(&st),
            &running(true, &["COS_PERSISTENT"], 1_020),
            &plan,
            "ch-a",
            1,
        );
        assert_eq!(st.sealed_partitions, vec!["COS_PERSISTENT".to_string()]);
        assert_eq!(
            guest_ready(&st),
            Some(("True".into(), "GuestAnnounced".into()))
        );
    }

    /// A stopped or rebooting guest has not become unsealed.
    #[test]
    fn sealed_partitions_are_sticky() {
        let plan = sealing_plan();
        let mut previous = ready_since(1_000);
        previous.sealed_partitions = vec!["COS_PERSISTENT".into()];
        previous.guest_installed = Some(true);
        let st = build_status(
            Some(&previous),
            &running(false, &[], 1_100),
            &plan,
            "ch-a",
            1,
        );
        assert_eq!(st.sealed_partitions, vec!["COS_PERSISTENT".to_string()]);
        assert_eq!(
            guest_ready(&st),
            Some(("True".into(), "GuestAnnounced".into()))
        );
    }

    /// A clone that cannot seal halts in its initramfs and says nothing:
    /// past the deadline, GuestReady is published False anyway.
    #[test]
    fn a_silent_sealing_guest_times_out() {
        let plan = sealing_plan();
        let timeout = i64::from(banlieue_api::common::FirstBootSealing::default().timeout_seconds);
        let before = build_status(
            Some(&ready_since(1_000)),
            &running(false, &[], 1_000 + timeout),
            &plan,
            "ch-a",
            1,
        );
        assert!(
            guest_ready(&before).is_none(),
            "nothing to say before the deadline"
        );
        let after = build_status(
            Some(&ready_since(1_000)),
            &running(false, &[], 1_001 + timeout),
            &plan,
            "ch-a",
            1,
        );
        assert_eq!(
            guest_ready(&after),
            Some(("False".into(), "FirstBootSealingTimeout".into()))
        );
    }

    /// A machine that does not seal ignores the line entirely.
    #[test]
    fn a_machine_without_sealing_ignores_sealed_reports() {
        let plan = tpm_plan();
        let st = build_status(
            None,
            &running(true, &["COS_PERSISTENT"], 1_000),
            &plan,
            "ch-a",
            1,
        );
        assert!(st.sealed_partitions.is_empty());
        assert_eq!(
            guest_ready(&st),
            Some(("True".into(), "GuestAnnounced".into()))
        );
    }

    /// Converge until the guest runs. A vTPM machine takes several passes,
    /// and its `swtpm_setup` finishes on its own time, as on a real host.
    async fn run_until_running(h: &FakeHost, plan: &MachinePlan) -> Observed {
        for i in 0..10 {
            let o = pass(h, plan, &PowerState::PoweredOn).await;
            if i == 0 && plan.tpm.is_some() {
                h.finish_tpm_setup(plan);
            }
            if o.phase == Phase::Running {
                return o;
            }
        }
        panic!("the machine never reached Running");
    }

    /// The host is asked for the report only for a sealing machine.
    #[tokio::test]
    async fn converge_reads_the_sealed_report_for_sealing_machines_only() {
        let plan = sealing_plan();
        let h = host(&plan);
        h.guest_reports_sealed(&plan, &["COS_PERSISTENT"]);
        let o = run_until_running(&h, &plan).await;
        assert_eq!(o.sealed, vec!["COS_PERSISTENT".to_string()]);
        assert!(o.now.as_second() > 0, "the pass stamps its own time");

        let plain = tpm_plan();
        let h = host(&plain);
        h.guest_reports_sealed(&plain, &["COS_PERSISTENT"]);
        let o = run_until_running(&h, &plain).await;
        assert!(o.sealed.is_empty());
    }

    // ------------------------------------------------------------------
    // The attestation signer (ADR-0146)
    // ------------------------------------------------------------------

    fn attesting_plan() -> MachinePlan {
        plan_machine(
            UID,
            MACHINE_NAME,
            "ch-a",
            &spec(),
            &crate::test_fixtures::with_attestation(config()),
            HOST_UID,
        )
        .unwrap()
    }

    fn signing(h: &FakeHost) -> std::collections::BTreeMap<String, String> {
        h.state.lock().unwrap().signing.clone()
    }

    /// Before the VM exists, so its helper can ask as soon as it boots; not
    /// before the VMM, which names the vsock the signer listens beside.
    #[tokio::test]
    async fn an_opted_in_host_starts_the_signer_before_the_vm_with_the_machine_uid() {
        let plan = attesting_plan();
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        pass(&h, &plan, &PowerState::PoweredOn).await;
        assert_eq!(signing(&h).get(&plan.uid), Some(&UID.to_string()));
        let calls = h.state.lock().unwrap().calls.clone();
        let at = |prefix: &str| calls.iter().position(|c| c.starts_with(prefix));
        let signer = at("ensure_attestation_signer").expect("signer started");
        assert!(signer < at("vm_create").expect("vm created"), "{calls:?}");
    }

    #[tokio::test]
    async fn a_host_that_did_not_opt_in_starts_no_signer() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        for _ in 0..3 {
            pass(&h, &plan, &PowerState::PoweredOn).await;
        }
        let s = h.state.lock().unwrap();
        assert!(s.signing.is_empty());
        assert!(s.signer_starts.is_empty());
    }

    #[tokio::test]
    async fn later_passes_do_not_start_a_second_signer() {
        let plan = attesting_plan();
        let h = host(&plan);
        for _ in 0..4 {
            pass(&h, &plan, &PowerState::PoweredOn).await;
        }
        assert_eq!(
            h.state.lock().unwrap().signer_starts.get(&plan.uid),
            Some(&1)
        );
    }

    #[tokio::test]
    async fn a_signer_that_died_is_started_again_by_the_next_pass() {
        let plan = attesting_plan();
        let h = booted(&plan).await;
        h.kill_signer(&plan);
        assert!(signing(&h).is_empty());
        pass(&h, &plan, &PowerState::PoweredOn).await;
        assert!(signing(&h).contains_key(&plan.uid));
        assert_eq!(
            h.state.lock().unwrap().signer_starts.get(&plan.uid),
            Some(&2)
        );
    }

    #[tokio::test]
    async fn a_provider_restart_brings_the_signer_back() {
        let plan = attesting_plan();
        let h = host(&plan);
        for _ in 0..2 {
            pass(&h, &plan, &PowerState::PoweredOn).await;
        }
        h.restart_provider();
        assert!(signing(&h).is_empty());
        pass(&h, &plan, &PowerState::PoweredOn).await;
        assert!(signing(&h).contains_key(&plan.uid));
    }

    #[tokio::test]
    async fn the_signer_stops_when_the_guest_is_powered_off() {
        let plan = attesting_plan();
        let h = host(&plan);
        for _ in 0..2 {
            pass(&h, &plan, &PowerState::PoweredOn).await;
        }
        for _ in 0..3 {
            pass(&h, &plan, &PowerState::PoweredOff).await;
        }
        assert!(signing(&h).is_empty());
    }

    /// The other power-off path: the VMM is already gone when the desired
    /// state turns to off.
    #[tokio::test]
    async fn the_signer_stops_when_a_dead_guest_is_powered_off() {
        let plan = attesting_plan();
        let h = booted(&plan).await;
        assert!(signing(&h).contains_key(&plan.uid));
        h.fail_unit(&plan.unit, "exit-code");
        pass(&h, &plan, &PowerState::PoweredOff).await;
        assert!(signing(&h).is_empty());
    }

    #[tokio::test]
    async fn the_signer_stops_when_the_machine_is_deleted() {
        let plan = attesting_plan();
        let h = host(&plan);
        for _ in 0..2 {
            pass(&h, &plan, &PowerState::PoweredOn).await;
        }
        teardown(&h, &plan).await.unwrap();
        assert!(signing(&h).is_empty());
    }

    /// As on a real host: the socket cannot be bound in a run directory that
    /// does not exist.
    #[tokio::test]
    async fn the_fake_refuses_a_signer_without_a_run_directory() {
        let plan = attesting_plan();
        let h = host(&plan);
        assert!(h.ensure_attestation_signer(&plan).await.is_err());
    }

    #[tokio::test]
    async fn an_opted_in_machine_publishes_its_attestation_subject() {
        let plan = attesting_plan();
        let o = observed(Phase::Running, vec![]);
        let st = build_status(None, &o, &plan, "ch-a", 1);
        assert_eq!(st.attestation_subject.as_deref(), Some(UID));
    }

    #[tokio::test]
    async fn a_machine_that_is_not_opted_in_publishes_none() {
        let plan = plan_for(&spec());
        let o = observed(Phase::Running, vec![]);
        let st = build_status(None, &o, &plan, "ch-a", 1);
        assert_eq!(st.attestation_subject, None);
    }

    /// The host config no longer opts in: the published subject is withdrawn.
    #[tokio::test]
    async fn a_withdrawn_opt_in_clears_the_published_subject() {
        let o = observed(Phase::Running, vec![]);
        let before = build_status(None, &o, &attesting_plan(), "ch-a", 1);
        assert!(before.attestation_subject.is_some());
        let after = build_status(Some(&before), &o, &plan_for(&spec()), "ch-a", 2);
        assert_eq!(after.attestation_subject, None);
    }

    // ------------------------------------------------------------------
    // A move's destination (ADR-0127): laid out as a start, filled by the move
    // ------------------------------------------------------------------

    async fn prepare(host: &FakeHost, plan: &MachinePlan) -> Result<bool> {
        prepare_move_in(host, plan, "db-01", Some("#cloud-config\n")).await
    }

    /// The first pass lays out the host side with an empty disk, never the image, and starts the
    /// VMM; the second finds it answering with no VM, and creates none.
    #[tokio::test]
    async fn a_destination_gets_an_empty_disk_and_an_empty_vmm() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        assert!(!prepare(&h, &plan).await.unwrap(), "the VMM is starting");
        {
            let s = h.state.lock().unwrap();
            assert!(s.calls.contains(&"empty_disk_for_move".to_string()));
            assert!(!s.calls.contains(&"ensure_os_disk".to_string()));
            assert!(s.seeds.contains_key(&plan.seed));
            assert!(s.taps.contains_key(&plan.nics[0].tap));
            assert_eq!(s.units.get(&plan.unit), Some(&UnitState::Active));
        }
        assert!(prepare(&h, &plan).await.unwrap(), "the VMM answers");
        assert_eq!(vm_state(&h, &plan), None, "no VM: the move brings it");
        let calls = h.state.lock().unwrap().calls.clone();
        assert_eq!(
            calls.iter().filter(|c| *c == "empty_disk_for_move").count(),
            1,
            "the disk is emptied once, before the VMM, never under it"
        );
    }

    #[tokio::test]
    async fn a_destination_whose_vmm_holds_a_vm_is_refused() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        prepare(&h, &plan).await.unwrap();
        h.vm_create(&plan).await.unwrap();
        assert!(prepare(&h, &plan).await.is_err());
    }

    #[tokio::test]
    async fn a_guest_with_a_vtpm_is_not_received() {
        let plan = tpm_plan();
        let h = host(&plan);
        assert!(prepare(&h, &plan).await.is_err());
        assert!(h.state.lock().unwrap().calls.is_empty(), "nothing laid out");
    }
    // ------------------------------------------------------------------
    // PCI passthrough (ADR-0136)
    // ------------------------------------------------------------------

    const GPU: &str = "0000:01:00.0";
    const GPU_GROUP: u32 = 1;
    const OTHER_GUEST: u32 = 2_000_007;

    fn gpu_config() -> crate::host_config::HostConfig {
        let mut c = config();
        c.device_classes = [("gpu".to_string(), vec![GPU.to_string()])].into();
        c
    }

    fn reservation() -> banlieue_api::infrastructure::ChDeviceStatus {
        banlieue_api::infrastructure::ChDeviceStatus {
            name: "gpu0".into(),
            device_class: "gpu".into(),
            address: GPU.into(),
            iommu_group: GPU_GROUP,
        }
    }

    fn gpu_plan() -> MachinePlan {
        let mut s = spec();
        s.devices = vec![banlieue_api::infrastructure::ChDeviceSpec {
            name: "gpu0".into(),
            device_class: "gpu".into(),
        }];
        plan_machine(UID, MACHINE_NAME, "ch-a", &s, &gpu_config(), HOST_UID)
            .unwrap()
            .with_devices(&[reservation()])
    }

    /// A fake host with the GPU usable and its node `node`.
    fn gpu_host(plan: &MachinePlan, node: crate::vfio::GroupNode) -> FakeHost {
        let h = host(plan);
        h.state.lock().unwrap().device_reports = [(
            "gpu".to_string(),
            crate::vfio::ClassReport {
                usable: vec![crate::vfio::Device {
                    address: GPU.into(),
                    group: GPU_GROUP,
                    vendor_device: Some("10de:1f02".into()),
                    node,
                }],
                problems: vec![],
            },
        )]
        .into();
        if let crate::vfio::GroupNode::Held(uid) = node {
            h.set_group_owner(GPU_GROUP, Some(uid));
        }
        h
    }

    fn node(h: &FakeHost) -> crate::vfio::GroupNode {
        h.group_node(GPU_GROUP)
    }

    /// Root grants before the VMM starts; the VM is created with the
    /// device by its sysfs path, and nothing else changes about the sandbox.
    #[tokio::test]
    async fn the_grant_runs_before_the_vmm_and_the_device_is_attached() {
        let plan = gpu_plan();
        let g = plan.grant.clone().unwrap();
        assert_eq!(g.unit, "banlieue-vfio@2000000.service");
        let h = gpu_host(&plan, crate::vfio::GroupNode::Free);
        let o = run_until_running(&h, &plan).await;
        assert!(o.devices_granted);
        assert_eq!(node(&h), crate::vfio::GroupNode::Held(HOST_UID));
        let s = h.state.lock().unwrap();
        assert_eq!(
            s.grant_requests.get(&g.request).map(String::as_str),
            Some("address=0000:01:00.0\n")
        );
        let grant_at = s
            .calls
            .iter()
            .position(|c| *c == format!("start_unit {}", g.unit));
        let vmm_at = s
            .calls
            .iter()
            .position(|c| *c == format!("start_unit {}", plan.unit));
        assert!(grant_at < vmm_at, "grant first: {:?}", s.calls);
        assert_eq!(
            s.vm_devices[&plan.unit],
            vec![(
                "gpu0".to_string(),
                std::path::PathBuf::from("/sys/bus/pci/devices/0000:01:00.0")
            )]
        );
        assert!(plan.guest.landlock, "the sandbox stays on");
    }

    /// The node's owner is the lock: a grant root refuses is reported as
    /// GrantFailed, the unit cleared so the next pass retries, and no VMM is
    /// started for a device the guest could not open.
    #[tokio::test]
    async fn a_refused_grant_is_reported_and_starts_no_vmm() {
        let plan = gpu_plan();
        let h = gpu_host(&plan, crate::vfio::GroupNode::Held(OTHER_GUEST));
        let o = pass(&h, &plan, &PowerState::PoweredOn).await;
        assert_eq!(o.phase, Phase::GrantingDevice);
        let e = converge(&h, &plan, "db-01", None, &PowerState::PoweredOn)
            .await
            .unwrap_err();
        assert!(
            matches!(e, Error::GrantFailed(ref why) if why.contains("held by guest uid 2000007")),
            "{e}"
        );
        let s = h.state.lock().unwrap();
        assert!(!s.units.contains_key(&plan.grant.clone().unwrap().unit));
        assert!(!s.units.contains_key(&plan.unit), "no VMM");
    }

    /// Power-off keeps the grant: the reservation stands and no other
    /// machine can take the device meanwhile.
    #[tokio::test]
    async fn power_off_keeps_the_grant() {
        let plan = gpu_plan();
        let h = gpu_host(&plan, crate::vfio::GroupNode::Free);
        run_until_running(&h, &plan).await;
        for _ in 0..3 {
            pass(&h, &plan, &PowerState::PoweredOff).await;
        }
        assert_eq!(node(&h), crate::vfio::GroupNode::Held(HOST_UID));
        let o = run_until_running(&h, &plan).await;
        assert!(o.devices_granted);
    }

    /// Deletion returns the group to root, after the VMM, and removes the
    /// request.
    #[tokio::test]
    async fn teardown_releases_the_group_after_the_vmm() {
        let plan = gpu_plan();
        let h = gpu_host(&plan, crate::vfio::GroupNode::Free);
        run_until_running(&h, &plan).await;
        teardown(&h, &plan).await.unwrap();
        assert_eq!(node(&h), crate::vfio::GroupNode::Free);
        let s = h.state.lock().unwrap();
        let g = plan.grant.clone().unwrap();
        assert!(!s.grant_requests.contains_key(&g.request));
        let vmm_stop = s
            .calls
            .iter()
            .position(|c| *c == format!("stop_unit {}", plan.unit));
        let grant_stop = s
            .calls
            .iter()
            .rposition(|c| *c == format!("stop_unit {}", g.unit));
        assert!(vmm_stop < grant_stop, "{:?}", s.calls);
    }

    /// A release that did not take keeps the finalizer (an error) and sets
    /// the grant up again, so the next teardown's stop releases once more.
    #[tokio::test]
    async fn a_failed_release_is_retried() {
        let plan = gpu_plan();
        let h = gpu_host(&plan, crate::vfio::GroupNode::Free);
        run_until_running(&h, &plan).await;
        h.state.lock().unwrap().release_fails = true;
        let e = teardown(&h, &plan).await.unwrap_err();
        assert!(matches!(e, Error::GrantFailed(_)), "{e}");
        assert_eq!(node(&h), crate::vfio::GroupNode::Held(HOST_UID));
        let g = plan.grant.clone().unwrap();
        assert_eq!(
            h.state.lock().unwrap().units.get(&g.unit),
            Some(&UnitState::Active)
        );
        h.state.lock().unwrap().release_fails = false;
        teardown(&h, &plan).await.unwrap();
        assert_eq!(node(&h), crate::vfio::GroupNode::Free);
    }

    /// The VMM is never created for a device its uid does not hold: the fake
    /// refuses it as the kernel would.
    #[tokio::test]
    async fn the_fake_refuses_a_device_the_guest_does_not_hold() {
        let plan = gpu_plan();
        let h = gpu_host(&plan, crate::vfio::GroupNode::Free);
        h.state
            .lock()
            .unwrap()
            .units
            .insert(plan.unit.clone(), UnitState::Active);
        let e = h.vm_create(&plan).await.unwrap_err();
        assert!(e.to_string().contains("VFIO group"), "{e}");
    }

    #[test]
    fn devices_assigned_is_true_once_granted_and_pending_before() {
        let plan = gpu_plan();
        let granted = Observed {
            phase: Phase::Running,
            devices_granted: true,
            ..Observed::default()
        };
        let st = build_status(None, &granted, &plan, "ch-a", 1);
        let c = st
            .conditions
            .iter()
            .find(|c| c.type_ == crate::devices::DEVICES_ASSIGNED)
            .unwrap();
        assert_eq!(
            (c.status.as_str(), c.reason.as_str()),
            ("True", "DeviceGranted")
        );
        let pending = Observed {
            phase: Phase::GrantingDevice,
            ..Observed::default()
        };
        let st = build_status(None, &pending, &plan, "ch-a", 1);
        let c = st
            .conditions
            .iter()
            .find(|c| c.type_ == crate::devices::DEVICES_ASSIGNED)
            .unwrap();
        assert_eq!(
            (c.status.as_str(), c.reason.as_str()),
            ("False", "GrantPending")
        );
        // A machine without devices has no such condition.
        let st = build_status(None, &granted, &plan_for(&spec()), "ch-a", 1);
        assert!(
            !st.conditions
                .iter()
                .any(|c| c.type_ == crate::devices::DEVICES_ASSIGNED)
        );
    }
    /// An active grant unit is not proof: a node recreated root's (a rebind,
    /// a rescan, a udev event) while the unit stays up is granted again before
    /// the VMM starts, instead of the VMM failing to open it (review #4).
    #[tokio::test]
    async fn a_node_recreated_under_an_active_grant_is_granted_again() {
        let plan = gpu_plan();
        let h = gpu_host(&plan, crate::vfio::GroupNode::Free);
        run_until_running(&h, &plan).await;
        for _ in 0..3 {
            pass(&h, &plan, &PowerState::PoweredOff).await;
        }
        // The node comes back root's; the unit is still active.
        h.set_group_owner(GPU_GROUP, None);
        let g = plan.grant.clone().unwrap();
        assert_eq!(
            h.state.lock().unwrap().units.get(&g.unit),
            Some(&UnitState::Active)
        );
        let o = run_until_running(&h, &plan).await;
        assert!(o.devices_granted);
        assert_eq!(node(&h), crate::vfio::GroupNode::Held(HOST_UID));
    }

    /// Release is judged on every group node, declared or not: one the uid
    /// still owns for a device no longer in the config keeps teardown from
    /// finishing, so the uid is never handed out holding it (review #2).
    #[tokio::test]
    async fn a_node_still_owned_for_an_undeclared_device_keeps_teardown_open() {
        let plan = gpu_plan();
        let h = gpu_host(&plan, crate::vfio::GroupNode::Free);
        run_until_running(&h, &plan).await;
        // The device leaves the config while the guest holds it, and the
        // release cannot see it.
        h.state.lock().unwrap().device_reports.clear();
        h.state.lock().unwrap().release_fails = true;
        let e = teardown(&h, &plan).await.unwrap_err();
        assert!(matches!(e, Error::GrantFailed(_)), "{e}");
        assert_eq!(node(&h), crate::vfio::GroupNode::Held(HOST_UID));
    }

    /// The fake releases only for an active unit, as systemd runs `ExecStop`
    /// for nothing else (review #15).
    #[tokio::test]
    async fn stopping_a_failed_grant_releases_nothing() {
        let plan = gpu_plan();
        let h = gpu_host(&plan, crate::vfio::GroupNode::Free);
        h.set_group_owner(GPU_GROUP, Some(HOST_UID));
        let g = plan.grant.clone().unwrap();
        h.state
            .lock()
            .unwrap()
            .units
            .insert(g.unit.clone(), UnitState::Failed);
        h.stop_unit(&g.unit).await.unwrap();
        assert_eq!(node(&h), crate::vfio::GroupNode::Held(HOST_UID));
    }

    /// Once granted, the start phases say so: `DevicesAssigned` does not drop
    /// back to `GrantPending` while the VMM starts (review nit 8).
    #[tokio::test]
    async fn the_vmm_start_phases_report_the_device_granted() {
        let plan = gpu_plan();
        let h = gpu_host(&plan, crate::vfio::GroupNode::Free);
        let mut seen = Vec::new();
        for _ in 0..8 {
            let o = pass(&h, &plan, &PowerState::PoweredOn).await;
            seen.push((o.phase.clone(), o.devices_granted));
            if o.phase == Phase::Running {
                break;
            }
        }
        assert!(
            seen.iter()
                .filter(|(p, _)| *p == Phase::StartingVmm)
                .all(|(_, granted)| *granted),
            "{seen:?}"
        );
        assert!(
            seen.iter().any(|(p, _)| *p == Phase::StartingVmm),
            "{seen:?}"
        );
    }

    /// ADR-0127 Decision 3: a move compares the guest's running VMM with its host's, so a
    /// running guest's machine reports the version its own VMM gives, and a stopped one none.
    #[tokio::test]
    async fn a_running_guest_reports_its_own_vmms_version() {
        let plan = plan_for(&spec());
        let h = host(&plan);
        pass(&h, &plan, &PowerState::PoweredOn).await;
        let o = pass(&h, &plan, &PowerState::PoweredOn).await;
        assert_eq!(o.vmm_version.as_deref(), Some("55.0.0"));
        let st = build_status(None, &o, &plan, "ch-a", 1);
        assert_eq!(st.vmm_version.as_deref(), Some("55.0.0"));
        let stopped = build_status(
            Some(&st),
            &observed(Phase::Stopped, vec![]),
            &plan,
            "ch-a",
            2,
        );
        assert_eq!(stopped.vmm_version, None);
    }
}
