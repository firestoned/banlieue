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

use banlieue_api::common::{condition_reasons, condition_types};
use banlieue_provider_sdk::status::set_condition;
use kube::ResourceExt;

use banlieue_api::banlieue::{
    MovePhase, ScheduledPlacement, VirtualMachine, VirtualMachineMove, VirtualMachineStatus,
};
use banlieue_api::infrastructure::{
    ChMachineIdentity, ChMoveIn, ChMoveInPhase, ChMoveInStatus, ChMoveOutPhase, ChMoveOutStatus,
    ChMovePeer, CloudHypervisorMachine,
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
    /// Where the destination's host listens for moves, as it publishes on its own `Provider`
    /// (`raw.moveEndpoint` of the recorded failure domain, ADR-0180). The source connects there
    /// and nowhere else.
    pub destination_endpoint: Option<&'a str>,
}

/// One step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Nothing to do until something changes.
    Wait,
    /// The move is finished.
    Done,
    /// Remove an earlier, finished move's `spec.moveOut` from the source machine, so this move
    /// can set its own (`moveOut.moveId` is immutable).
    ClearMoveOut,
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
            if move_out.move_id != id {
                return earlier_move_out(source, &move_out.move_id);
            }
            let Some(destination) = i.destination else {
                return Step::CreateDestination;
            };
            let destination_peered = destination
                .spec
                .move_in
                .as_ref()
                .is_some_and(|m| m.peer.is_some());
            if move_out.peer.is_none() || !destination_peered {
                return peers(out, inn, i.destination_endpoint).unwrap_or(Step::Wait);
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
    // ADR-0180: the source connects only where the destination's host publishes, and a machine
    // report that says otherwise is forged or stale.
    let Some(published) = i.destination_endpoint else {
        return Some("the destination host publishes no move endpoint".into());
    };
    if let Some(reported) = inn.and_then(|s| s.endpoint.as_deref())
        && reported != published
    {
        return Some(format!(
            "the destination reported endpoint {reported}, its host publishes {published}"
        ));
    }
    if let Some(s) = inn.filter(|s| s.phase == ChMoveInPhase::Failed) {
        return Some(format!(
            "the destination failed: {}",
            s.message.as_deref().unwrap_or("no message")
        ));
    }
    None
}

/// What to do about a source still marked by an earlier move (`earlier`): clear it once that
/// move is over there (its report says `Resumed` or `Failed`, or it never reported), and wait
/// while it may still run. One move per VM at a time is admission's rule (`MoveInProgress`).
fn earlier_move_out(source: &CloudHypervisorMachine, earlier: &str) -> Step {
    let reported = source
        .status
        .as_ref()
        .and_then(|s| s.move_out.as_ref())
        .filter(|r| r.move_id == earlier)
        .map(|r| r.phase);
    match reported {
        None | Some(ChMoveOutPhase::Resumed | ChMoveOutPhase::Failed) => Step::ClearMoveOut,
        Some(_) => Step::Wait,
    }
}

/// Each side's peer, once both sides have published: the destination's certificate and its
/// host's published endpoint for the source, the source's certificate for the destination.
fn peers(
    out: Option<&ChMoveOutStatus>,
    inn: Option<&ChMoveInStatus>,
    endpoint: Option<&str>,
) -> Option<Step> {
    let source_certificate = out?.certificate.clone()?;
    let inn = inn?;
    Some(Step::SetPeers {
        source_peer: ChMovePeer {
            certificate: inn.certificate.clone()?,
            // The host's own published value, never the machine's report (ADR-0180).
            endpoint: Some(endpoint?.to_string()),
        },
        destination_peer: ChMovePeer {
            certificate: source_certificate,
            endpoint: None,
        },
    })
}

/// What an admitted move asks of the VM reconciler (Decision 11).
#[derive(Clone, Debug, PartialEq)]
pub enum Hold {
    /// No admitted, unfinished move: reconcile as usual.
    None,
    /// Keep the VM where its status says, without scheduling or applying.
    Moving {
        /// The guest is paused at cutover: `Ready=False`, reason `Moving`.
        paused: bool,
    },
    /// Switch the VM to the destination in one status write.
    Switch {
        /// The placement admission recorded.
        placement: ScheduledPlacement,
        /// The destination machine's name, for `infrastructureRef`.
        machine: String,
    },
}

/// What the VM reconciler does about an admitted move of `vm` (Decision 11).
///
/// An admitted, unfinished move holds the VM where its status says: the VM reconciler mirrors
/// status and neither schedules nor applies, so drift never answers a move with a recreate.
/// Once the destination machine is committed and `Running`, the VM switches to the placement
/// admission recorded, in the VM reconciler's own status write: one writer of `scheduled` and
/// `infrastructureRef`. `destination` is the move's destination machine, if it exists.
#[must_use]
pub fn move_hold(
    vm: &VirtualMachine,
    moves: &[VirtualMachineMove],
    destination: Option<&CloudHypervisorMachine>,
) -> Hold {
    let name = vm.name_any();
    let Some((mv, status)) = moves
        .iter()
        .filter(|m| m.spec.vm_ref.name == name)
        .filter_map(|m| Some((m, m.status.as_ref()?)))
        .find(|(_, s)| {
            !s.phase.is_terminal() && s.phase != MovePhase::Pending && s.destination.is_some()
        })
    else {
        return Hold::None;
    };
    let id = mv.metadata.uid.as_deref().unwrap_or_default();
    let machine = destination_machine_name(&name, id);
    let current = vm
        .status
        .as_ref()
        .and_then(|s| s.infrastructure_ref.as_ref())
        .map(|r| r.name.as_str());
    if current == Some(machine.as_str()) {
        return Hold::Moving { paused: false };
    }
    let committed_and_running = destination
        .filter(|d| d.name_any() == machine)
        .is_some_and(|d| {
            d.spec
                .move_in
                .as_ref()
                .is_some_and(|m| m.move_id == id && m.commit)
                && d.status
                    .as_ref()
                    .and_then(|s| s.move_in.as_ref())
                    .is_some_and(|s| s.move_id == id && s.phase == ChMoveInPhase::Running)
        });
    if committed_and_running && let Some(placement) = status.destination_placement.clone() {
        return Hold::Switch { placement, machine };
    }
    Hold::Moving {
        paused: status.phase == MovePhase::HandingOver,
    }
}

/// `built`, the machine the normal builder made for the destination, as the move's destination
/// (Decisions 4 and 6): named after the VM and the move, with the source's identity (its own,
/// or the one it carried from an earlier move) so the guest keeps its MAC, taps, directory and
/// EK subject, and with `moveIn` so the destination provider prepares to receive.
#[must_use]
pub fn into_destination(
    built: CloudHypervisorMachine,
    source: &CloudHypervisorMachine,
    vm: &str,
    move_id: &str,
) -> CloudHypervisorMachine {
    let source_name = source.name_any();
    let source_uid = source.metadata.uid.clone().unwrap_or_default();
    let (identity_name, identity_uid) = source.spec.derived_identity(&source_name, &source_uid);
    let identity = ChMachineIdentity {
        name: identity_name.to_string(),
        uid: identity_uid.to_string(),
    };
    let mut d = built;
    d.metadata.name = Some(destination_machine_name(vm, move_id));
    d.metadata.uid = None;
    d.metadata.resource_version = None;
    d.metadata.creation_timestamp = None;
    d.metadata.generation = None;
    d.metadata.managed_fields = None;
    d.spec.identity = Some(identity);
    d.spec.move_in = Some(ChMoveIn {
        move_id: move_id.to_string(),
        peer: None,
        commit: false,
        // The migrated VM config names the source's run directory, keyed by its guest uid.
        host_uid: source.status.as_ref().and_then(|s| s.host_uid),
    });
    d.spec.move_out = None;
    d.status = None;
    d
}

/// The VM's status while a move holds it: `base` (the mirror of its current machine) with
/// `Migrating=True`, `Ready=False` while the guest is paused, and at the switch the recorded
/// placement and the destination machine, together (Decision 11).
#[must_use]
pub fn held_status(
    mut base: VirtualMachineStatus,
    hold: &Hold,
    generation: i64,
) -> VirtualMachineStatus {
    if matches!(hold, Hold::None) {
        return base;
    }
    set_condition(
        &mut base.conditions,
        condition_types::MIGRATING,
        "True",
        condition_reasons::MOVING,
        "a VirtualMachineMove is moving this VM to another host of its zone",
        generation,
    );
    match hold {
        Hold::Moving { paused: true } => set_condition(
            &mut base.conditions,
            condition_types::READY,
            "False",
            condition_reasons::MOVING,
            "the guest is paused while it is handed to its new host",
            generation,
        ),
        Hold::Switch { placement, machine } => {
            base.scheduled = Some(placement.clone());
            if let Some(r) = base.infrastructure_ref.as_mut() {
                r.name.clone_from(machine);
            }
        }
        Hold::Moving { paused: false } | Hold::None => {}
    }
    base
}

/// Removes the `Migrating` condition a move's hold wrote, once nothing holds the VM. The VM
/// reconciler's normal path carries conditions forward, so without this a moved VM would show
/// `Migrating=True` for good. Returns whether there was one.
pub fn clear_finished_move(status: &mut VirtualMachineStatus) -> bool {
    let before = status.conditions.len();
    status.conditions.retain(|c| {
        !(c.type_ == condition_types::MIGRATING && c.reason == condition_reasons::MOVING)
    });
    status.conditions.len() != before
}

#[cfg(test)]
#[path = "move_plan_tests.rs"]
mod move_plan_tests;
