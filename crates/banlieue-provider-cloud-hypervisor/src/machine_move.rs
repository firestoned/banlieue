// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The machine reconciler's part in a move (ADR-0127): one pass of [`crate::moving::out_step`]
//! or [`crate::moving::in_step`], acted on. Returns `None` when the machine converges as usual
//! this pass, and the action to return otherwise.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use banlieue_api::infrastructure::{
    ChMoveIn, ChMoveInPhase, ChMoveInStatus, ChMoveOut, ChMoveOutPhase, ChMoveOutStatus,
    CloudHypervisorMachineStatus,
};
use banlieue_cloud_hypervisor::VmState;
use kube::runtime::controller::Action;
use tracing::{info, warn};

use crate::error::Result;
use crate::host::HostOps;
use crate::machine::prepare_move_in;
use crate::moving::{
    GuestFiles, InStep, MoveVmm, OutStep, in_step, initial_in, initial_out, out_step, settle_out,
};
use crate::plan::MachinePlan;
use crate::reconciler::Context;

/// How often a machine in a move is looked at while its run streams.
const MOVE_POLL: Duration = Duration::from_secs(2);
/// How often a destination waiting for its empty VMM is looked at.
const PREPARE_POLL: Duration = Duration::from_secs(1);

/// [`HostOps`] bound to one machine's plan, as a run's VMM.
struct HostVmm {
    host: Arc<dyn HostOps>,
    plan: MachinePlan,
}

#[async_trait]
impl MoveVmm for HostVmm {
    async fn pause(&self) -> std::result::Result<(), String> {
        self.host
            .vm_pause(&self.plan)
            .await
            .map_err(|e| e.to_string())
    }
    async fn resume(&self) -> std::result::Result<(), String> {
        self.host
            .vm_resume(&self.plan)
            .await
            .map_err(|e| e.to_string())
    }
    async fn send_migration(&self, url: &str) -> std::result::Result<(), String> {
        self.host
            .vm_send_migration(&self.plan, url)
            .await
            .map_err(|e| e.to_string())
    }
    async fn receive_migration(&self, url: &str) -> std::result::Result<(), String> {
        // The received VM binds the guest's vsock like a booted one does.
        self.host
            .remove_stale_vsock_socket(&self.plan)
            .await
            .map_err(|e| e.to_string())?;
        self.host
            .vm_receive_migration(&self.plan, url)
            .await
            .map_err(|e| e.to_string())
    }
    async fn socket_ready(&self, path: &std::path::Path) -> std::result::Result<bool, String> {
        self.host
            .migration_socket_ready(&self.plan, path)
            .await
            .map_err(|e| e.to_string())
    }
    async fn stop(&self) -> std::result::Result<(), String> {
        self.host
            .stop_unit(&self.plan.unit)
            .await
            .map_err(|e| e.to_string())
    }
    async fn tap_macs(&self) -> std::result::Result<Vec<(String, [u8; 6])>, String> {
        self.host
            .vm_tap_macs(&self.plan)
            .await
            .map_err(|e| e.to_string())
    }
    /// Only this guest's own taps: the peer names them, and a pinned peer is still not trusted
    /// to re-address any other interface on this host.
    async fn set_tap_mac(&self, tap: &str, mac: [u8; 6]) -> std::result::Result<(), String> {
        if !self.plan.nics.iter().any(|n| n.tap == tap) {
            return Err(format!(
                "the source named tap {tap}, which is not this guest's"
            ));
        }
        self.host
            .set_tap_mac(tap, mac)
            .await
            .map_err(|e| format!("setting tap {tap}'s address: {e}"))
    }
}

/// What a pass does about a move, and the status to publish with it.
pub(crate) struct MovePass {
    /// `None`: converge as usual. `Some`: return this action without converging.
    pub action: Option<Action>,
    /// The status to publish first, if it changed.
    pub status: Option<CloudHypervisorMachineStatus>,
}

impl MovePass {
    fn converge() -> Self {
        Self {
            action: None,
            status: None,
        }
    }
    fn hold(action: Action) -> Self {
        Self {
            action: Some(action),
            status: None,
        }
    }
}

fn with_out(
    previous: Option<&CloudHypervisorMachineStatus>,
    r: ChMoveOutStatus,
) -> CloudHypervisorMachineStatus {
    let mut st = previous.cloned().unwrap_or_default();
    st.move_out = Some(r);
    st
}

fn with_in(
    previous: Option<&CloudHypervisorMachineStatus>,
    r: ChMoveInStatus,
) -> CloudHypervisorMachineStatus {
    let mut st = previous.cloned().unwrap_or_default();
    st.move_in = Some(r);
    st
}

fn out_ended(
    previous: Option<&CloudHypervisorMachineStatus>,
    mo: &ChMoveOut,
    phase: ChMoveOutPhase,
    message: Option<String>,
) -> CloudHypervisorMachineStatus {
    let mut r = previous
        .and_then(|s| s.move_out.clone())
        .filter(|r| r.move_id == mo.move_id)
        .unwrap_or_else(|| initial_out(&mo.move_id));
    r.phase = phase;
    if message.is_some() {
        r.message = message;
    }
    with_out(previous, r)
}

fn in_ended(
    previous: Option<&CloudHypervisorMachineStatus>,
    mi: &ChMoveIn,
    phase: ChMoveInPhase,
    message: Option<String>,
) -> CloudHypervisorMachineStatus {
    let mut r = previous
        .and_then(|s| s.move_in.clone())
        .filter(|r| r.move_id == mi.move_id)
        .unwrap_or_else(|| initial_in(&mi.move_id));
    r.phase = phase;
    if message.is_some() {
        r.message = message;
    }
    with_in(previous, r)
}

/// The source's pass.
pub(crate) async fn source_pass(
    ctx: &Context,
    uid: &str,
    mo: &ChMoveOut,
    plan: &MachinePlan,
    previous: Option<&CloudHypervisorMachineStatus>,
) -> Result<MovePass> {
    let running = ctx.moves.has_out(uid);
    let reported = previous.and_then(|s| s.move_out.as_ref());
    Ok(match out_step(mo, reported, running) {
        OutStep::Start => {
            let Some(section) = ctx.config.r#move.as_ref() else {
                let st = out_ended(
                    previous,
                    mo,
                    ChMoveOutPhase::Failed,
                    Some("this host has no [move] section".into()),
                );
                return Ok(MovePass {
                    action: Some(Action::await_change()),
                    status: Some(st),
                });
            };
            info!(move_id = %mo.move_id, unit = %plan.unit, "move out starting");
            let vmm = Arc::new(HostVmm {
                host: ctx.host.clone(),
                plan: plan.clone(),
            });
            ctx.moves.start_out(
                uid,
                mo.clone(),
                vmm,
                GuestFiles::of(plan),
                section.idle_timeout(),
            );
            MovePass {
                action: Some(Action::requeue(MOVE_POLL)),
                status: Some(with_out(previous, initial_out(&mo.move_id))),
            }
        }
        OutStep::Drive => match ctx.moves.drive_out(uid, mo).map(|r| settle_out(mo, r)) {
            Some(r) => MovePass {
                action: Some(Action::requeue(MOVE_POLL)),
                status: (reported != Some(&r)).then(|| with_out(previous, r)),
            },
            None => MovePass::hold(Action::requeue(Duration::ZERO)),
        },
        OutStep::HoldSent => {
            // Sent: this host keeps no running copy. Stopping is idempotent.
            ctx.host.stop_unit(&plan.unit).await?;
            MovePass::hold(Action::await_change())
        }
        OutStep::ColdBoot => {
            warn!(move_id = %mo.move_id, "aborted after the guest was sent; booting it from its disk");
            MovePass {
                action: None,
                status: Some(out_ended(previous, mo, ChMoveOutPhase::Resumed, None)),
            }
        }
        OutStep::AbortUnstarted => MovePass {
            action: None,
            status: Some(out_ended(previous, mo, ChMoveOutPhase::Resumed, None)),
        },
        OutStep::Converge => MovePass::converge(),
        OutStep::Lost => {
            warn!(move_id = %mo.move_id, "move out lost to a provider restart");
            // A guest paused by the lost cutover is resumed; one already sent is booted from its
            // disk by the converge that follows. Commit was never written: the controller aborts.
            let paused = matches!(
                ctx.host.vm_info(plan).await.ok().flatten().map(|i| i.state),
                Some(VmState::Paused)
            );
            if paused && let Err(e) = ctx.host.vm_resume(plan).await {
                warn!(error = %e, "resuming the guest after a lost move");
            }
            MovePass {
                action: None,
                status: Some(out_ended(
                    previous,
                    mo,
                    ChMoveOutPhase::Failed,
                    Some("the provider restarted during the move".into()),
                )),
            }
        }
    })
}

/// The destination's pass.
pub(crate) async fn destination_pass(
    ctx: &Context,
    uid: &str,
    mi: &ChMoveIn,
    plan: &MachinePlan,
    hostname: &str,
    user_data: Option<&str>,
    previous: Option<&CloudHypervisorMachineStatus>,
) -> Result<MovePass> {
    let running = ctx.moves.has_in(uid);
    let reported = previous.and_then(|s| s.move_in.as_ref());
    let failed = |why: String| MovePass {
        action: Some(Action::await_change()),
        status: Some(in_ended(previous, mi, ChMoveInPhase::Failed, Some(why))),
    };
    Ok(match in_step(mi, reported, running) {
        InStep::Prepare => {
            let Some(section) = ctx.config.r#move.as_ref() else {
                return Ok(failed("this host has no [move] section".into()));
            };
            match prepare_move_in(ctx.host.as_ref(), plan, hostname, user_data).await {
                Ok(false) => MovePass {
                    action: Some(Action::requeue(PREPARE_POLL)),
                    status: reported
                        .is_none()
                        .then(|| with_in(previous, initial_in(&mi.move_id))),
                },
                Ok(true) => {
                    let endpoint = match ctx.moves.listener.bind(section.listen).await {
                        Ok(a) => a,
                        Err(why) => return Ok(failed(why)),
                    };
                    info!(move_id = %mi.move_id, unit = %plan.unit, %endpoint, "move in listening");
                    let vmm = Arc::new(HostVmm {
                        host: ctx.host.clone(),
                        plan: plan.clone(),
                    });
                    ctx.moves.start_in(
                        uid,
                        mi.clone(),
                        vmm,
                        GuestFiles::of(plan),
                        endpoint,
                        section.idle_timeout(),
                    );
                    MovePass::hold(Action::requeue(Duration::from_millis(200)))
                }
                Err(e) => failed(e.to_string()),
            }
        }
        InStep::Drive => match ctx.moves.drive_in(uid, mi) {
            Some(r) => MovePass {
                action: Some(Action::requeue(MOVE_POLL)),
                status: (reported != Some(&r)).then(|| with_in(previous, r)),
            },
            None => MovePass::hold(Action::requeue(Duration::ZERO)),
        },
        InStep::HoldReceived | InStep::HoldFailed => MovePass::hold(Action::await_change()),
        InStep::Commit => {
            info!(move_id = %mi.move_id, unit = %plan.unit, "committed; resuming the moved guest");
            // Idempotent: a pass whose status patch failed finds the guest already running.
            match ctx.host.vm_info(plan).await?.map(|i| i.state) {
                Some(VmState::Paused) => ctx.host.vm_resume(plan).await?,
                Some(VmState::Running) => {}
                other => {
                    return Ok(failed(format!(
                        "committed, but the received guest is {other:?}, not paused"
                    )));
                }
            }
            MovePass {
                action: Some(Action::requeue(Duration::ZERO)),
                status: Some(in_ended(previous, mi, ChMoveInPhase::Running, None)),
            }
        }
        InStep::Converge => MovePass::converge(),
        InStep::Lost => failed("the provider restarted during the move".into()),
    })
}

#[cfg(test)]
#[path = "machine_move_tests.rs"]
mod machine_move_tests;
