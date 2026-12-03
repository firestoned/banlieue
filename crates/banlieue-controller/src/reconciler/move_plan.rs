// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The steps of an admitted move (ADR-0127 Decisions 4, 5, 11 and 12), as a pure function.
//!
//! The controller drives a move through each machine's spec and reads each host's progress from
//! its machine's status, one step per reconcile:
//!
//! | Phase | Waits for | Then |
//! | --- | --- | --- |
//! | `Preparing` | | `spec.moveOut` on the source, the destination machine created |
//! | `Preparing` | both sides' certificates, the destination's endpoint | each copied to the other's `peer` |
//! | `Preparing` | the source copying | `Copying` |
//! | `Copying` | the source `Precopied` | `cutover` |
//! | `HandingOver` | the source `Sent` and the destination `Received` | `commit` (Decision 5) |
//! | `HandingOver` | the destination `Running` | the VM switched, the source deleted, `Succeeded` |
//!
//! Before `commit`, any failure aborts (Decision 12): a side reporting `Failed`, the source
//! resuming, either host not `Ready` and `Alive`, either machine gone, or the move deleted while
//! it may still be cancelled. **Once `commit` is written nothing aborts**: the destination may
//! already run the guest and write its disk, so the source copy is never booted again.
//!
//! A machine's report counts only for this move: its `moveId` must be the move's UID.

use banlieue_api::banlieue::{MovePhase, VirtualMachineMove};
use banlieue_api::infrastructure::{
    ChMoveInPhase, ChMoveInStatus, ChMoveOutPhase, ChMoveOutStatus, ChMovePeer,
    CloudHypervisorMachine,
};

/// Everything the next step depends on.
pub struct PlanInputs<'a> {
    /// The move.
    pub mv: &'a VirtualMachineMove,
    /// The VM's machine on the source.
    pub source: Option<&'a CloudHypervisorMachine>,
    /// The machine created on the destination.
    pub destination: Option<&'a CloudHypervisorMachine>,
    /// The source Provider is Ready with an Alive heartbeat.
    pub source_alive: bool,
    /// The destination Provider is Ready with an Alive heartbeat.
    pub destination_alive: bool,
    /// The VM's status already names the destination.
    pub vm_on_destination: bool,
    /// The move is being deleted.
    pub deleting: bool,
}

/// One step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Nothing to do until something changes.
    Wait,
    /// The move is finished.
    Done,
    /// Set `spec.moveOut` on the source machine.
    SetMoveOut,
    /// Create the destination machine.
    CreateDestination,
    /// Copy each side's certificate (and the destination's endpoint) to the other.
    SetPeers {
        /// For the source's `moveOut.peer`.
        source_peer: ChMovePeer,
        /// For the destination's `moveIn.peer`.
        destination_peer: ChMovePeer,
    },
    /// Record a phase.
    EnterPhase(MovePhase),
    /// Set `spec.moveOut.cutover`.
    Cutover,
    /// Set `spec.moveIn.commit`.
    Commit,
    /// Point the VM's status at the destination.
    SwitchVm,
    /// Delete the source machine.
    DeleteSource,
    /// Record success.
    Succeed,
    /// Abort before commit.
    Abort {
        /// Why.
        message: String,
    },
    /// Let a finished move be deleted.
    RemoveFinalizer,
}

/// The destination machine's name: the VM's, then the move's UID's first eight alphanumerics
/// (Decision 4). A moved VM's machine name is therefore not stable; its identity is.
#[must_use]
pub fn destination_machine_name(vm: &str, move_id: &str) -> String {
    let short: String = move_id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(8)
        .collect();
    format!("{vm}-{short}")
}

/// The next step.
#[must_use]
pub fn next_step(i: &PlanInputs<'_>) -> Step {
    let phase = i.mv.status.as_ref().map(|s| s.phase).unwrap_or_default();
    if phase.is_terminal() {
        return if i.deleting {
            Step::RemoveFinalizer
        } else {
            Step::Done
        };
    }
    let id = i.mv.metadata.uid.as_deref().unwrap_or_default();
    let out = i
        .source
        .and_then(|m| m.status.as_ref()?.move_out.as_ref())
        .filter(|s| s.move_id == id);
    let inn = i
        .destination
        .and_then(|m| m.status.as_ref()?.move_in.as_ref())
        .filter(|s| s.move_id == id);
    let committed = i
        .destination
        .and_then(|m| m.spec.move_in.as_ref())
        .is_some_and(|m| m.move_id == id && m.commit);
    if committed {
        return if !i.vm_on_destination {
            if inn.is_some_and(|s| s.phase == ChMoveInPhase::Running) {
                Step::SwitchVm
            } else {
                Step::Wait
            }
        } else if i.source.is_some() {
            Step::DeleteSource
        } else {
            Step::Succeed
        };
    }
    if let Some(message) = failure(i, phase, out, inn) {
        return Step::Abort { message };
    }
    let out_phase = out.map(|s| s.phase);
    let in_phase = inn.map(|s| s.phase);
    match phase {
        MovePhase::Preparing => {
            let Some(source) = i.source else {
                return Step::Wait;
            };
            let Some(move_out) = source.spec.move_out.as_ref() else {
                return Step::SetMoveOut;
            };
            let Some(destination) = i.destination else {
                return Step::CreateDestination;
            };
            let destination_peered = destination
                .spec
                .move_in
                .as_ref()
                .is_some_and(|m| m.peer.is_some());
            if move_out.peer.is_none() || !destination_peered {
                return peers(out, inn).unwrap_or(Step::Wait);
            }
            if matches!(
                out_phase,
                Some(ChMoveOutPhase::Copying | ChMoveOutPhase::Precopied)
            ) {
                Step::EnterPhase(MovePhase::Copying)
            } else {
                Step::Wait
            }
        }
        MovePhase::Copying if out_phase == Some(ChMoveOutPhase::Precopied) => Step::Cutover,
        MovePhase::HandingOver
            if out_phase == Some(ChMoveOutPhase::Sent)
                && in_phase == Some(ChMoveInPhase::Received) =>
        {
            Step::Commit
        }
        _ => Step::Wait,
    }
}

/// Why the move must abort, if it must. Only called before `commit`.
fn failure(
    i: &PlanInputs<'_>,
    phase: MovePhase,
    out: Option<&ChMoveOutStatus>,
    inn: Option<&ChMoveInStatus>,
) -> Option<String> {
    if i.deleting && phase.is_cancellable() {
        return Some("the move was deleted before its handover".into());
    }
    if i.source.is_none() {
        return Some("the source machine is gone".into());
    }
    if !i.source_alive {
        return Some("the source host is not Ready with an Alive heartbeat".into());
    }
    if i.destination.is_none() && phase != MovePhase::Preparing {
        return Some("the destination machine is gone".into());
    }
    if !i.destination_alive {
        return Some("the destination host is not Ready with an Alive heartbeat".into());
    }
    if let Some(s) = out {
        match s.phase {
            ChMoveOutPhase::Failed => {
                return Some(format!(
                    "the source failed: {}",
                    s.message.as_deref().unwrap_or("no message")
                ));
            }
            ChMoveOutPhase::Resumed => {
                return Some("the source resumed the guest".into());
            }
            _ => {}
        }
    }
    if let Some(s) = inn.filter(|s| s.phase == ChMoveInPhase::Failed) {
        return Some(format!(
            "the destination failed: {}",
            s.message.as_deref().unwrap_or("no message")
        ));
    }
    None
}

/// Each side's peer, once both sides have published: the destination's certificate and
/// endpoint for the source, the source's certificate for the destination.
fn peers(out: Option<&ChMoveOutStatus>, inn: Option<&ChMoveInStatus>) -> Option<Step> {
    let source_certificate = out?.certificate.clone()?;
    let inn = inn?;
    Some(Step::SetPeers {
        source_peer: ChMovePeer {
            certificate: inn.certificate.clone()?,
            endpoint: Some(inn.endpoint.clone()?),
        },
        destination_peer: ChMovePeer {
            certificate: source_certificate,
            endpoint: None,
        },
    })
}

#[cfg(test)]
#[path = "move_plan_tests.rs"]
mod move_plan_tests;
