// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for [`super::super::move_plan`] (ADR-0127 Decisions 4, 5, 11 and 12).

#[cfg(test)]
mod tests {
    use banlieue_api::banlieue::{
        MovePhase, VirtualMachineMove, VirtualMachineMoveSpec, VirtualMachineMoveStatus,
    };
    use banlieue_api::common::LocalObjectReference;
    use banlieue_api::infrastructure::{
        ChMoveIn, ChMoveInPhase, ChMoveInStatus, ChMoveOut, ChMoveOutPhase, ChMoveOutStatus,
        ChMovePeer, CloudHypervisorMachine,
    };

    use super::super::*;

    const ID: &str = "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0";

    fn a_move(phase: MovePhase) -> VirtualMachineMove {
        let mut m = VirtualMachineMove::new(
            "drain-web-0",
            VirtualMachineMoveSpec {
                vm_ref: LocalObjectReference {
                    name: "web-0".into(),
                },
                target: None,
            },
        );
        m.metadata.uid = Some(ID.into());
        m.status = Some(VirtualMachineMoveStatus {
            phase,
            source: Some("src".into()),
            destination: Some("dst".into()),
            ..Default::default()
        });
        m
    }

    fn machine(name: &str) -> CloudHypervisorMachine {
        let mut m: CloudHypervisorMachine = serde_json::from_value(serde_json::json!({
            "apiVersion": "infrastructure.banlieue.io/v1alpha1",
            "kind": "CloudHypervisorMachine",
            "metadata": {"name": name, "namespace": "apps", "uid": format!("uid-{name}")},
            "spec": {
                "providerRef": { "name": "src" },
                "cpus": { "boot": 2 },
                "memory": { "sizeMiB": 2048 },
                "storageClass": "default",
                "bootSource": { "kind": "image", "image": "debian-13.raw" },
                "osDiskSizeGiB": 10,
                "nics": []
            },
        }))
        .unwrap();
        m.status = Some(Default::default());
        m
    }

    /// The source, with `spec.moveOut` set and reporting `phase` for this move.
    fn source(phase: Option<ChMoveOutPhase>, peered: bool) -> CloudHypervisorMachine {
        let mut m = machine("web-0");
        m.spec.move_out = Some(ChMoveOut {
            move_id: ID.into(),
            peer: peered.then(|| ChMovePeer {
                certificate: "DST-CERT".into(),
                endpoint: Some("192.0.2.12:7443".into()),
            }),
            cutover: false,
            abort: false,
        });
        m.status.as_mut().unwrap().move_out = phase.map(|phase| ChMoveOutStatus {
            move_id: ID.into(),
            phase,
            certificate: Some("SRC-CERT".into()),
            bytes_total: None,
            bytes_sent: None,
            message: None,
        });
        m
    }

    /// The destination, with `spec.moveIn` set and reporting `phase` for this move.
    fn destination(phase: Option<ChMoveInPhase>, peered: bool) -> CloudHypervisorMachine {
        let mut m = machine("web-0-0f1e2d3c");
        m.spec.move_in = Some(ChMoveIn {
            move_id: ID.into(),
            peer: peered.then(|| ChMovePeer {
                certificate: "SRC-CERT".into(),
                endpoint: None,
            }),
            commit: false,
            host_uid: None,
        });
        m.status.as_mut().unwrap().move_in = phase.map(|phase| ChMoveInStatus {
            move_id: ID.into(),
            phase,
            certificate: Some("DST-CERT".into()),
            endpoint: Some("192.0.2.12:7443".into()),
            message: None,
        });
        m
    }

    struct Case {
        mv: VirtualMachineMove,
        src: Option<CloudHypervisorMachine>,
        dst: Option<CloudHypervisorMachine>,
        src_alive: bool,
        dst_alive: bool,
        vm_on_destination: bool,
        deleting: bool,
        /// What the destination's host publishes on its Provider (ADR-0180).
        endpoint: Option<String>,
    }

    impl Case {
        fn new(
            phase: MovePhase,
            src: Option<CloudHypervisorMachine>,
            dst: Option<CloudHypervisorMachine>,
        ) -> Self {
            Self {
                mv: a_move(phase),
                src,
                dst,
                src_alive: true,
                dst_alive: true,
                vm_on_destination: false,
                deleting: false,
                endpoint: Some("192.0.2.12:7443".into()),
            }
        }

        fn step(&self) -> Step {
            next_step(&PlanInputs {
                mv: &self.mv,
                source: self.src.as_ref(),
                destination: self.dst.as_ref(),
                source_alive: self.src_alive,
                destination_alive: self.dst_alive,
                vm_on_destination: self.vm_on_destination,
                deleting: self.deleting,
                destination_endpoint: self.endpoint.as_deref(),
            })
        }
    }

    fn aborts(s: &Step) -> bool {
        matches!(s, Step::Abort { .. })
    }

    // --- Preparing -----------------------------------------------------------

    #[test]
    fn preparing_marks_the_source_then_creates_the_destination() {
        let mut bare = machine("web-0");
        bare.status = Some(Default::default());
        assert_eq!(
            Case::new(MovePhase::Preparing, Some(bare), None).step(),
            Step::SetMoveOut
        );
        assert_eq!(
            Case::new(MovePhase::Preparing, Some(source(None, false)), None).step(),
            Step::CreateDestination
        );
    }

    /// The source marked by an earlier move of the same VM, which reported `phase` for it.
    fn source_of_an_earlier_move(phase: Option<ChMoveOutPhase>) -> CloudHypervisorMachine {
        let mut m = source(phase, true);
        m.spec.move_out.as_mut().unwrap().move_id = "an-earlier-move".into();
        m.spec.move_out.as_mut().unwrap().abort = true;
        if let Some(r) = m.status.as_mut().unwrap().move_out.as_mut() {
            r.move_id = "an-earlier-move".into();
        }
        m
    }

    /// Found live: a move that ended `Failed` left its `moveOut` on the source, and the next
    /// move of the same VM waited for ever (`moveOut.moveId` is immutable). A `moveOut` whose
    /// move is over is removed first, then this move's is set.
    #[test]
    fn a_finished_moves_move_out_is_cleared_before_the_next_move() {
        for phase in [
            None,
            Some(ChMoveOutPhase::Resumed),
            Some(ChMoveOutPhase::Failed),
        ] {
            let c = Case::new(
                MovePhase::Preparing,
                Some(source_of_an_earlier_move(phase)),
                None,
            );
            assert_eq!(c.step(), Step::ClearMoveOut, "{phase:?}");
        }
    }

    /// A `moveOut` whose move may still be running is never touched: the guest may be paused,
    /// or already at the other host.
    #[test]
    fn a_running_moves_move_out_is_left_alone() {
        for phase in [
            ChMoveOutPhase::Preparing,
            ChMoveOutPhase::Copying,
            ChMoveOutPhase::Precopied,
            ChMoveOutPhase::Sent,
        ] {
            let c = Case::new(
                MovePhase::Preparing,
                Some(source_of_an_earlier_move(Some(phase))),
                None,
            );
            assert_eq!(c.step(), Step::Wait, "{phase:?}");
        }
    }

    #[test]
    fn the_destination_is_named_after_the_vm_and_the_move() {
        assert_eq!(destination_machine_name("web-0", ID), "web-0-0f1e2d3c");
    }

    #[test]
    fn peers_are_copied_once_both_sides_published() {
        let c = Case::new(
            MovePhase::Preparing,
            Some(source(Some(ChMoveOutPhase::Preparing), false)),
            Some(destination(Some(ChMoveInPhase::Listening), false)),
        );
        assert_eq!(
            c.step(),
            Step::SetPeers {
                source_peer: ChMovePeer {
                    certificate: "DST-CERT".into(),
                    endpoint: Some("192.0.2.12:7443".into()),
                },
                destination_peer: ChMovePeer {
                    certificate: "SRC-CERT".into(),
                    endpoint: None,
                },
            }
        );
    }

    /// ADR-0180 Decision 2: the source's endpoint is what the destination's host publishes on
    /// its own Provider, never what the destination machine reports.
    #[test]
    fn the_source_connects_where_the_destination_host_publishes() {
        let mut c = Case::new(
            MovePhase::Preparing,
            Some(source(Some(ChMoveOutPhase::Preparing), false)),
            Some(destination(Some(ChMoveInPhase::Listening), false)),
        );
        // The machine reports nothing: the host's published value is still used.
        c.dst
            .as_mut()
            .unwrap()
            .status
            .as_mut()
            .unwrap()
            .move_in
            .as_mut()
            .unwrap()
            .endpoint = None;
        let Step::SetPeers { source_peer, .. } = c.step() else {
            panic!("peers");
        };
        assert_eq!(source_peer.endpoint.as_deref(), Some("192.0.2.12:7443"));
    }

    /// ADR-0180 Decision 3: a report that disagrees with the host is forged or stale.
    #[test]
    fn a_destination_report_that_disagrees_with_its_host_aborts() {
        let mut c = Case::new(
            MovePhase::Preparing,
            Some(source(Some(ChMoveOutPhase::Preparing), false)),
            Some(destination(Some(ChMoveInPhase::Listening), false)),
        );
        c.endpoint = Some("198.51.100.7:7443".into());
        let s = c.step();
        assert!(aborts(&s), "{s:?}");
        let Step::Abort { message: reason } = s else {
            unreachable!()
        };
        assert!(reason.contains("198.51.100.7:7443"), "{reason}");
        assert!(reason.contains("192.0.2.12:7443"), "{reason}");
    }

    #[test]
    fn a_destination_host_that_publishes_no_endpoint_aborts_before_commit() {
        let mut c = Case::new(
            MovePhase::Preparing,
            Some(source(Some(ChMoveOutPhase::Preparing), false)),
            Some(destination(Some(ChMoveInPhase::Listening), false)),
        );
        c.endpoint = None;
        assert!(aborts(&c.step()));
    }

    #[test]
    fn nothing_is_copied_before_both_sides_published() {
        let c = Case::new(
            MovePhase::Preparing,
            Some(source(None, false)),
            Some(destination(Some(ChMoveInPhase::Listening), false)),
        );
        assert_eq!(c.step(), Step::Wait);
        let c = Case::new(
            MovePhase::Preparing,
            Some(source(Some(ChMoveOutPhase::Preparing), false)),
            Some(destination(Some(ChMoveInPhase::Preparing), false)),
        );
        let mut d = c.dst.clone().unwrap();
        d.status
            .as_mut()
            .unwrap()
            .move_in
            .as_mut()
            .unwrap()
            .certificate = None;
        let c = Case { dst: Some(d), ..c };
        assert_eq!(c.step(), Step::Wait);
    }

    #[test]
    fn a_report_for_another_move_is_ignored() {
        let mut s = source(Some(ChMoveOutPhase::Preparing), false);
        s.status
            .as_mut()
            .unwrap()
            .move_out
            .as_mut()
            .unwrap()
            .move_id = "old-move".into();
        let c = Case::new(
            MovePhase::Preparing,
            Some(s),
            Some(destination(Some(ChMoveInPhase::Listening), false)),
        );
        assert_eq!(c.step(), Step::Wait);
        let mut s = source(Some(ChMoveOutPhase::Failed), true);
        s.status
            .as_mut()
            .unwrap()
            .move_out
            .as_mut()
            .unwrap()
            .move_id = "old-move".into();
        let c = Case::new(
            MovePhase::Copying,
            Some(s),
            Some(destination(Some(ChMoveInPhase::Listening), true)),
        );
        assert!(
            !aborts(&c.step()),
            "an old move's failure is not this one's"
        );
    }

    #[test]
    fn copying_starts_when_the_source_does() {
        let c = Case::new(
            MovePhase::Preparing,
            Some(source(Some(ChMoveOutPhase::Copying), true)),
            Some(destination(Some(ChMoveInPhase::Listening), true)),
        );
        assert_eq!(c.step(), Step::EnterPhase(MovePhase::Copying));
    }

    // --- Copying and cutover --------------------------------------------------

    #[test]
    fn cutover_once_the_precopy_is_done() {
        let c = Case::new(
            MovePhase::Copying,
            Some(source(Some(ChMoveOutPhase::Copying), true)),
            Some(destination(Some(ChMoveInPhase::Listening), true)),
        );
        assert_eq!(c.step(), Step::Wait);
        let c = Case::new(
            MovePhase::Copying,
            Some(source(Some(ChMoveOutPhase::Precopied), true)),
            Some(destination(Some(ChMoveInPhase::Listening), true)),
        );
        assert_eq!(c.step(), Step::Cutover);
    }

    // --- Handover and commit (Decision 5) -----------------------------------

    #[test]
    fn commit_only_after_sent_and_received() {
        for (out, inn) in [
            (ChMoveOutPhase::Precopied, ChMoveInPhase::Listening),
            (ChMoveOutPhase::Sent, ChMoveInPhase::Listening),
            (ChMoveOutPhase::Precopied, ChMoveInPhase::Received),
        ] {
            let c = Case::new(
                MovePhase::HandingOver,
                Some(source(Some(out), true)),
                Some(destination(Some(inn), true)),
            );
            assert_eq!(c.step(), Step::Wait, "{out:?} {inn:?}");
        }
        let c = Case::new(
            MovePhase::HandingOver,
            Some(source(Some(ChMoveOutPhase::Sent), true)),
            Some(destination(Some(ChMoveInPhase::Received), true)),
        );
        assert_eq!(c.step(), Step::Commit);
    }

    fn committed(dst_phase: ChMoveInPhase) -> Case {
        let mut d = destination(Some(dst_phase), true);
        d.spec.move_in.as_mut().unwrap().commit = true;
        Case::new(
            MovePhase::HandingOver,
            Some(source(Some(ChMoveOutPhase::Sent), true)),
            Some(d),
        )
    }

    #[test]
    fn after_commit_the_vm_switches_then_the_source_goes_then_it_succeeds() {
        assert_eq!(committed(ChMoveInPhase::Received).step(), Step::Wait);
        assert_eq!(committed(ChMoveInPhase::Running).step(), Step::SwitchVm);
        let mut c = committed(ChMoveInPhase::Running);
        c.vm_on_destination = true;
        assert_eq!(c.step(), Step::DeleteSource);
        c.src = None;
        assert_eq!(c.step(), Step::Succeed);
    }

    #[test]
    fn once_committed_nothing_ever_aborts() {
        // Decision 12: the destination may already run the guest and write its disk.
        let mut c = committed(ChMoveInPhase::Received);
        c.dst_alive = false;
        assert!(!aborts(&c.step()));
        let mut c = committed(ChMoveInPhase::Failed);
        c.deleting = true;
        assert!(!aborts(&c.step()));
        let mut c = committed(ChMoveInPhase::Received);
        c.src = None;
        assert!(!aborts(&c.step()));
        // A host that stops publishing its endpoint after commit changes nothing (ADR-0180).
        let mut c = committed(ChMoveInPhase::Received);
        c.endpoint = None;
        assert!(!aborts(&c.step()));
    }

    // --- Failure before commit (Decision 12) --------------------------------

    #[test]
    fn a_failure_on_either_side_before_commit_aborts() {
        for phase in [
            MovePhase::Preparing,
            MovePhase::Copying,
            MovePhase::HandingOver,
        ] {
            let c = Case::new(
                phase,
                Some(source(Some(ChMoveOutPhase::Failed), true)),
                Some(destination(Some(ChMoveInPhase::Listening), true)),
            );
            assert!(aborts(&c.step()), "{phase:?}");
            let c = Case::new(
                phase,
                Some(source(Some(ChMoveOutPhase::Copying), true)),
                Some(destination(Some(ChMoveInPhase::Failed), true)),
            );
            assert!(aborts(&c.step()), "{phase:?}");
        }
    }

    #[test]
    fn a_destination_host_gone_after_sent_but_before_commit_aborts() {
        let mut c = Case::new(
            MovePhase::HandingOver,
            Some(source(Some(ChMoveOutPhase::Sent), true)),
            Some(destination(Some(ChMoveInPhase::Received), true)),
        );
        c.dst_alive = false;
        assert!(aborts(&c.step()));
    }

    #[test]
    fn a_source_host_gone_fails_the_move() {
        let mut c = Case::new(
            MovePhase::Copying,
            Some(source(Some(ChMoveOutPhase::Copying), true)),
            Some(destination(Some(ChMoveInPhase::Listening), true)),
        );
        c.src_alive = false;
        assert!(aborts(&c.step()));
        let c = Case::new(
            MovePhase::Copying,
            None,
            Some(destination(Some(ChMoveInPhase::Listening), true)),
        );
        assert!(aborts(&c.step()));
    }

    #[test]
    fn a_destination_machine_deleted_before_commit_aborts() {
        let c = Case::new(
            MovePhase::Copying,
            Some(source(Some(ChMoveOutPhase::Copying), true)),
            None,
        );
        assert!(aborts(&c.step()));
    }

    // --- Cancellation (Decision 2) ------------------------------------------

    #[test]
    fn deleting_a_cancellable_move_aborts_it() {
        for phase in [MovePhase::Preparing, MovePhase::Copying] {
            let mut c = Case::new(
                phase,
                Some(source(Some(ChMoveOutPhase::Copying), true)),
                Some(destination(Some(ChMoveInPhase::Listening), true)),
            );
            c.deleting = true;
            assert!(aborts(&c.step()), "{phase:?}");
        }
    }

    #[test]
    fn deleting_a_move_from_handing_over_runs_it_to_the_end() {
        let mut c = Case::new(
            MovePhase::HandingOver,
            Some(source(Some(ChMoveOutPhase::Sent), true)),
            Some(destination(Some(ChMoveInPhase::Received), true)),
        );
        c.deleting = true;
        assert_eq!(c.step(), Step::Commit);
    }

    #[test]
    fn a_finished_move_lets_go_when_deleted_and_otherwise_rests() {
        for phase in [MovePhase::Succeeded, MovePhase::Failed, MovePhase::Rejected] {
            let mut c = Case::new(phase, None, None);
            assert_eq!(c.step(), Step::Done, "{phase:?}");
            c.deleting = true;
            assert_eq!(c.step(), Step::RemoveFinalizer, "{phase:?}");
        }
    }

    #[test]
    fn an_abort_names_what_went_wrong() {
        let mut s = source(Some(ChMoveOutPhase::Failed), true);
        s.status
            .as_mut()
            .unwrap()
            .move_out
            .as_mut()
            .unwrap()
            .message = Some("disk copy failed: no space left".into());
        let c = Case::new(
            MovePhase::Copying,
            Some(s),
            Some(destination(Some(ChMoveInPhase::Listening), true)),
        );
        let Step::Abort { message } = c.step() else {
            panic!("not an abort")
        };
        assert!(message.contains("no space left"), "{message}");
    }

    // --- The VM reconciler's hold (Decision 11) -----------------------------

    use banlieue_api::banlieue::{
        MigrationPolicy, PlacementSpec, ScheduledPlacement, VirtualMachine, VirtualMachineSpec,
        VirtualMachineStatus,
    };
    use banlieue_api::common::{PowerState, TypedObjectReference};

    fn placement(provider: &str) -> ScheduledPlacement {
        ScheduledPlacement {
            provider_name: provider.into(),
            provider_class: "cloud-hypervisor".into(),
            failure_domain: provider.into(),
            resolved_storage: vec![],
            resolved_networks: vec![],
            scheduled_at: None,
        }
    }

    /// `web-0` with its machine `machine`.
    fn vm_on(machine: &str) -> VirtualMachine {
        let mut vm = VirtualMachine::new(
            "web-0",
            VirtualMachineSpec {
                class_ref: LocalObjectReference { name: "c".into() },
                image_ref: LocalObjectReference { name: "i".into() },
                placement: PlacementSpec::default(),
                desired_power_state: PowerState::PoweredOn,
                user_data: None,
                migration_policy: MigrationPolicy::Automatic,
                paused: false,
                network_overrides: Vec::new(),
                hardware_override: None,
                folder: None,
            },
        );
        vm.status = Some(VirtualMachineStatus {
            scheduled: Some(placement("src")),
            infrastructure_ref: Some(TypedObjectReference {
                api_group: "infrastructure.banlieue.io".into(),
                kind: "CloudHypervisorMachine".into(),
                name: machine.into(),
                namespace: None,
            }),
            ..Default::default()
        });
        vm
    }

    fn admitted(phase: MovePhase) -> VirtualMachineMove {
        let mut m = a_move(phase);
        m.status.as_mut().unwrap().destination_placement = Some(placement("dst"));
        m
    }

    #[test]
    fn no_admitted_unfinished_move_holds_nothing() {
        let vm = vm_on("web-0");
        assert_eq!(move_hold(&vm, &[], None), Hold::None);
        for phase in [
            MovePhase::Pending,
            MovePhase::Succeeded,
            MovePhase::Failed,
            MovePhase::Rejected,
        ] {
            assert_eq!(
                move_hold(&vm, &[a_move(phase)], None),
                Hold::None,
                "{phase:?}"
            );
        }
        let mut other = admitted(MovePhase::Copying);
        other.spec.vm_ref.name = "web-1".into();
        assert_eq!(move_hold(&vm, &[other], None), Hold::None);
    }

    #[test]
    fn an_admitted_move_holds_the_vm_where_it_is() {
        let vm = vm_on("web-0");
        for phase in [MovePhase::Preparing, MovePhase::Copying] {
            assert_eq!(
                move_hold(&vm, &[admitted(phase)], None),
                Hold::Moving { paused: false },
                "{phase:?}"
            );
        }
    }

    #[test]
    fn the_guest_is_paused_from_cutover_until_the_switch() {
        let vm = vm_on("web-0");
        let d = destination(Some(ChMoveInPhase::Received), true);
        assert_eq!(
            move_hold(&vm, &[admitted(MovePhase::HandingOver)], Some(&d)),
            Hold::Moving { paused: true }
        );
    }

    #[test]
    fn the_vm_switches_to_the_recorded_placement_once_committed_and_running() {
        let vm = vm_on("web-0");
        let mut d = destination(Some(ChMoveInPhase::Running), true);
        d.spec.move_in.as_mut().unwrap().commit = true;
        assert_eq!(
            move_hold(&vm, &[admitted(MovePhase::HandingOver)], Some(&d)),
            Hold::Switch {
                placement: placement("dst"),
                machine: "web-0-0f1e2d3c".into(),
            }
        );
        // Running without commit is not a switch: commit is the controller's alone.
        let d = destination(Some(ChMoveInPhase::Running), true);
        assert_eq!(
            move_hold(&vm, &[admitted(MovePhase::HandingOver)], Some(&d)),
            Hold::Moving { paused: true }
        );
    }

    #[test]
    fn once_switched_the_vm_is_held_but_not_paused() {
        let vm = vm_on("web-0-0f1e2d3c");
        let mut d = destination(Some(ChMoveInPhase::Running), true);
        d.spec.move_in.as_mut().unwrap().commit = true;
        assert_eq!(
            move_hold(&vm, &[admitted(MovePhase::HandingOver)], Some(&d)),
            Hold::Moving { paused: false }
        );
    }

    #[test]
    fn a_move_without_a_recorded_placement_never_switches() {
        let vm = vm_on("web-0");
        let mut m = a_move(MovePhase::HandingOver);
        m.status.as_mut().unwrap().destination_placement = None;
        let mut d = destination(Some(ChMoveInPhase::Running), true);
        d.spec.move_in.as_mut().unwrap().commit = true;
        assert_eq!(
            move_hold(&vm, &[m], Some(&d)),
            Hold::Moving { paused: true }
        );
    }

    // --- The destination machine (Decisions 4 and 6) -------------------------

    #[test]
    fn the_destination_takes_the_source_identity_and_its_move() {
        let built = machine("web-0");
        let src = machine("web-0");
        let d = into_destination(built, &src, "web-0", ID);
        assert_eq!(d.metadata.name.as_deref(), Some("web-0-0f1e2d3c"));
        let id = d.spec.identity.as_ref().unwrap();
        assert_eq!((id.name.as_str(), id.uid.as_str()), ("web-0", "uid-web-0"));
        let m = d.spec.move_in.as_ref().unwrap();
        assert_eq!(m.move_id, ID);
        assert!(m.peer.is_none() && !m.commit);
        assert!(d.spec.move_out.is_none());
        assert!(d.metadata.uid.is_none() && d.metadata.resource_version.is_none());
    }

    #[test]
    fn the_destination_takes_the_source_guest_uid() {
        // ADR-0127 Decision 6, amended: the migrated VM config names the source's run
        // directory, keyed by its guest uid, so the destination must run as that uid.
        let mut src = machine("web-0");
        src.status.as_mut().unwrap().host_uid = Some(2_000_007);
        let d = into_destination(machine("web-0"), &src, "web-0", ID);
        assert_eq!(d.spec.move_in.unwrap().host_uid, Some(2_000_007));
    }

    #[test]
    fn a_guest_moved_twice_keeps_its_first_identity() {
        let mut src = machine("web-0-aaaaaaaa");
        src.spec.identity = Some(banlieue_api::infrastructure::ChMachineIdentity {
            name: "web-0".into(),
            uid: "uid-web-0".into(),
        });
        let d = into_destination(machine("web-0"), &src, "web-0", ID);
        let id = d.spec.identity.as_ref().unwrap();
        assert_eq!((id.name.as_str(), id.uid.as_str()), ("web-0", "uid-web-0"));
    }

    // --- The VM's status while held (Decision 11) ----------------------------

    use banlieue_api::common::{condition_reasons, condition_types};

    fn cond<'a>(
        s: &'a VirtualMachineStatus,
        t: &str,
    ) -> Option<&'a k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition> {
        s.conditions.iter().find(|c| c.type_ == t)
    }

    #[test]
    fn a_held_vm_is_migrating_and_ready_unless_paused() {
        let base = vm_on("web-0").status.unwrap();
        let s = held_status(base.clone(), &Hold::Moving { paused: false }, 4);
        let m = cond(&s, condition_types::MIGRATING).unwrap();
        assert_eq!(
            (m.status.as_str(), m.reason.as_str()),
            ("True", condition_reasons::MOVING)
        );
        assert_eq!(m.observed_generation, Some(4));
        assert!(
            cond(&s, condition_types::READY).is_none(),
            "Ready is the mirror's, not the hold's"
        );
        assert_eq!(s.scheduled, base.scheduled);
        let s = held_status(base, &Hold::Moving { paused: true }, 4);
        let r = cond(&s, condition_types::READY).unwrap();
        assert_eq!(
            (r.status.as_str(), r.reason.as_str()),
            ("False", condition_reasons::MOVING)
        );
    }

    #[test]
    fn the_switch_writes_placement_and_machine_together() {
        let base = vm_on("web-0").status.unwrap();
        let s = held_status(
            base,
            &Hold::Switch {
                placement: placement("dst"),
                machine: "web-0-0f1e2d3c".into(),
            },
            4,
        );
        assert_eq!(s.scheduled.as_ref().unwrap().provider_name, "dst");
        let r = s.infrastructure_ref.as_ref().unwrap();
        assert_eq!(r.name, "web-0-0f1e2d3c");
        assert_eq!(r.kind, "CloudHypervisorMachine");
        assert_eq!(cond(&s, condition_types::MIGRATING).unwrap().status, "True");
    }

    #[test]
    fn a_finished_move_leaves_no_migrating_condition() {
        // Found against a real API server: the normal path carries conditions forward, so
        // Migrating stayed True after the move succeeded.
        let base = vm_on("web-0-0f1e2d3c").status.unwrap();
        let mut s = held_status(base, &Hold::Moving { paused: false }, 4);
        assert!(clear_finished_move(&mut s));
        assert!(cond(&s, condition_types::MIGRATING).is_none());
        assert!(!clear_finished_move(&mut s), "nothing left to clear");
        // A Migrating condition that is not a move's is not ours to remove.
        s.conditions
            .push(k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition {
                type_: condition_types::MIGRATING.into(),
                status: "True".into(),
                reason: "Relocating".into(),
                message: String::new(),
                observed_generation: None,
                last_transition_time: k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                    k8s_openapi::jiff::Timestamp::UNIX_EPOCH,
                ),
            });
        assert!(!clear_finished_move(&mut s));
    }
}
