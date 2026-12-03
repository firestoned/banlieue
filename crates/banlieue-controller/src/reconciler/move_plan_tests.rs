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
}
