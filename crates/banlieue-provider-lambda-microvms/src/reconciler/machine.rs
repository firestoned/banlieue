// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `LambdaMicrovmMachine` reconciler: a scheduled VM becomes one MicroVM
//! (ADR-0169 Decision 3).
//!
//! ```text
//! GetMicrovm by the recorded ID, or RunMicrovm (client token from the UID)
//!   ->  record the ID at once  ->  observe state, endpoint, start, expiry
//!   ->  GuestReady  ->  suspend or resume  ->  patch status
//! ```
//!
//! The decisions live in [`converge`] and [`finalize`], which take
//! `&dyn LambdaMicrovmsApi` and no Kubernetes client, so the whole lifecycle
//! is unit-tested against `FakeLambdaMicrovms`. [`reconcile`] only wires
//! them to the API server.
//!
//! # Launch
//!
//! One `RunMicrovm`, with `clientToken` = [`client_token_for`] the machine's
//! UID: a retry, after a crash between the call and the status write, is the
//! same MicroVM, never a second one (ADR-0168 Decision 5). The returned ID is
//! recorded in `status.microvmId` in the same pass and `spec.providerID`
//! becomes `lambda-microvms:///<region>/<id>`. The request carries the
//! spec's image, version, payload, duration and egress connectors, and the
//! `Provider`'s execution role, key and idle policy, read from the
//! `Provider` at launch so whoever writes the machine cannot drop them.
//!
//! Before launching, the single-object refusals are checked again
//! ([`LambdaMicrovmMachineSpec::validate`]: payload size, duration, size,
//! image shape, no `PoweredOff`), and a machine whose `Provider` is not of
//! class `lambda-microvms` is refused ([`provider_class_refusal`]).
//!
//! Launches are paced to the account's `RunMicrovm` rate per process
//! ([`crate::pacer`]): a launch that would come too soon is requeued.
//!
//! # Observe
//!
//! The service has no watch, so the MicroVM is read again by its recorded
//! ID: every [`FAST_POLL`] while it is `PENDING`, `SUSPENDING` or
//! `TERMINATING` (or a power change is under way), every [`STEADY_POLL`]
//! while steady. A `ResourceNotFound` for a recorded ID means terminated and
//! gone.
//!
//! - `GuestReady` is `True` on `RUNNING` (the guest's `/run` hook answered
//!   200) and stays `True` while `SUSPENDING` and `SUSPENDED`: a suspended
//!   member is ready, not broken. `initialization.provisioned` is sticky
//!   (non-negotiable 6).
//! - `observedPowerState` is `PoweredOn` while `RUNNING` and `Suspended`
//!   while `SUSPENDED`.
//! - `expiresAt` is `startedAt` plus the maximum duration.
//! - `addresses` is one `ExternalDNS`: the MicroVM's endpoint host.
//!
//! # Power
//!
//! `desiredPowerState: Suspended` on a `RUNNING` MicroVM calls
//! `SuspendMicrovm`; `PoweredOn` on a `SUSPENDED` one calls `ResumeMicrovm`,
//! unless the `Provider`'s idle policy has `autoResume`: then the service
//! suspended it for idleness and resumes it on its first request, so a
//! suspended MicroVM is at `PoweredOn` and is left alone. A conflict (the
//! MicroVM already in transition) is waited out. A MicroVM suspended or
//! resumed by its idle policy is simply observed.
//!
//! # The end
//!
//! A MicroVM that ends is never relaunched in place: `terminationReason`
//! says why ([`termination_reason`]) and the owner decides.
//!
//! - `Expired`: it reached its maximum duration. The service gives no reason
//!   code for this, so the times decide.
//! - `RunHookFailed`: it went from `PENDING` to terminating without ever
//!   being seen `RUNNING`.
//! - `Deleted`: banlieue terminated it (the machine was deleted).
//! - `Failed`: anything else, with the service's `stateReason`.
//!
//! # Errors
//!
//! `ServiceQuotaExceeded` and `InsufficientCapacity` are recorded as failed
//! creates (`VMCreated=False`, reasons `QuotaExceeded` and
//! `InsufficientCapacity`) and wait the shared back-off
//! ([`create_backoff`], ADR-0158 Decision 7). There is no zone to skip, so
//! `InsufficientCapacity` is deliberately **not** the `ZoneUnavailable`
//! contract: the controller has nowhere else to place the machine, and the
//! machine waits. Throttling waits the service's `retryAfterSeconds` when it
//! gives one.
//!
//! # Deletion
//!
//! The finalizer calls `TerminateMicrovm` (idempotent) and comes off once
//! the MicroVM is `TERMINATED` or its ID is gone. A machine that never
//! recorded an ID has nothing to terminate; a MicroVM whose launch response
//! was lost is the orphan sweep's (its ID is recorded nowhere).

use std::sync::Arc;
use std::time::{Duration, Instant};

use banlieue_api::banlieue::{LambdaMicrovmsIdlePolicy, Provider};
use banlieue_api::common::{
    MachineAddress, MachineAddressType, PowerState, allocation, condition_types,
};
use banlieue_api::infrastructure::{
    LAMBDA_MICROVMS_PROVIDER_CLASS, LambdaMicrovmMachine, LambdaMicrovmMachineSpec,
    LambdaMicrovmMachineStatus, LambdaMicrovmTerminationReason, lambda_microvm_provider_id,
};
use banlieue_aws::lambda_microvms::{IdlePolicy, Microvm, MicrovmState, RunMicrovmRequest};
use banlieue_aws::{Error as AwsError, LambdaMicrovmsApi};
use banlieue_cloud::create_retry::{self, CreateFailure, CreateFailureClass};
pub use banlieue_cloud::create_retry::{
    CREATE_RETRY_BACKOFF, CREATE_RETRY_BACKOFF_FACTOR, CREATE_RETRY_BACKOFF_MAX, create_backoff,
};
use banlieue_provider_sdk::finalizer::{ensure_finalizer, remove_finalizer};
use banlieue_provider_sdk::ssa::{
    FIELD_MANAGER_PROVIDER_LAMBDA_MICROVMS, apply_provider_id, apply_status,
};
use banlieue_provider_sdk::status::{condition_status, find_condition, set_condition};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use kube::{ResourceExt, api::Api, runtime::controller::Action};
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};

use crate::client::checked_connection;
use crate::context::Context;
use crate::error::{Error, Result};
use crate::pacer::LaunchPacer;

/// Finalizer holding a `LambdaMicrovmMachine` until its MicroVM is
/// terminated.
pub const MACHINE_FINALIZER: &str = "banlieue.io/lambdamicrovmmachine";
/// Condition type: the MicroVM exists (or why launching it failed). The
/// controller reads it (ADR-0173).
pub const VM_CREATED: &str = allocation::VM_CREATED;
/// How soon a MicroVM in transition (`PENDING`, `SUSPENDING`,
/// `TERMINATING`, or a power change under way) is read again: launches and
/// suspends take about a second (ADR-0168 Decision 7).
pub const FAST_POLL: Duration = Duration::from_secs(3);
/// How often a steady MicroVM (`RUNNING` or `SUSPENDED`, as desired) is read
/// again: the service has no watch, and an idle policy or the maximum
/// duration can change it with no request from banlieue.
pub const STEADY_POLL: Duration = Duration::from_secs(60);
/// How often a machine that can change no more (terminated, or a spec it
/// refuses) is looked at again; only an edit or a delete moves it, and those
/// arrive by watch.
pub const TERMINAL_REQUEUE: Duration = Duration::from_secs(600);
/// How soon a terminating MicroVM is read again during deletion.
pub const DELETE_POLL: Duration = Duration::from_secs(5);
/// After throttling when the service gave no `retryAfterSeconds`: the client
/// has already retried the call with jittered back-off.
pub const THROTTLED_REQUEUE: Duration = Duration::from_secs(30);
/// After an AWS failure that may pass (a 5xx, the transport, the
/// credential). Long enough that a refused credential does not send the
/// token to STS every few seconds per machine.
pub const AWS_ERROR_REQUEUE: Duration = Duration::from_secs(30);
/// How long after `RunMicrovm` returned an ID that a not-found read of it is
/// still "not visible yet" rather than gone: the service's reads are
/// eventually consistent (roadmap 25 phase 0).
pub const VISIBILITY_GRACE: Duration = Duration::from_secs(30);
/// What precedes the hex SHA-256 of the UID in a client token.
pub const CLIENT_TOKEN_PREFIX: &str = "banlieue-";

/// Stable `reason` strings on `Ready`, `GuestReady` and `VMCreated`.
pub mod reasons {
    /// The MicroVM is at its desired power state.
    pub const MICROVM_READY: &str = "MicrovmReady";
    /// The MicroVM exists.
    pub const MICROVM_EXISTS: &str = "MicrovmExists";
    /// `spec.validate()` refused the spec; nothing was sent.
    pub const INVALID_SPEC: &str = "InvalidSpec";
    /// The machine's `Provider` is not of class `lambda-microvms`.
    pub const WRONG_PROVIDER_CLASS: &str = "WrongProviderClass";
    /// `RunMicrovm` returned the MicroVM; a read does not show it yet.
    pub const CREATING: &str = "Creating";
    /// Waiting for this process's next launch slot.
    pub const AWAITING_LAUNCH_SLOT: &str = "AwaitingLaunchSlot";
    /// The MicroVM is `PENDING`: its snapshot is restoring and `/run` runs.
    pub const MICROVM_PENDING: &str = "MicrovmPending";
    /// The account's baseline-memory quota would be exceeded.
    pub const QUOTA_EXCEEDED: &str = banlieue_cloud::create_retry::reasons::QUOTA_EXCEEDED;
    /// The service has no capacity now. Not `ZoneUnavailable`: there is no
    /// zone to skip, so the machine waits (ADR-0169 Decision 3).
    pub const INSUFFICIENT_CAPACITY: &str = "InsufficientCapacity";
    /// The service or the role's policy refused the launch.
    pub const CREATE_REFUSED: &str = banlieue_cloud::create_retry::reasons::CREATE_REFUSED;
    /// The service throttled the call.
    pub const THROTTLED: &str = "Throttled";
    /// The service or STS failed or was unreachable.
    pub const AWS_ERROR: &str = "AwsError";
    /// Not yet at the desired power state.
    pub const AWAITING_POWER_STATE: &str = "AwaitingPowerState";
    /// The MicroVM is in a state this provider does not know.
    pub const UNKNOWN_STATE: &str = "UnknownState";
    /// `GuestReady=True`: the MicroVM reached `RUNNING`, so `/run` answered.
    pub const RUN_HOOK_SUCCEEDED: &str = "RunHookSucceeded";
    /// `GuestReady=False`: `/run` has not answered yet.
    pub const AWAITING_RUN_HOOK: &str = "AwaitingRunHook";
    /// `GuestReady=False`: the MicroVM ended.
    pub const MICROVM_TERMINATED: &str = "MicrovmTerminated";
}

/// Reasons after which a launch waits for [`create_backoff`].
const BACKOFF_REASONS: [&str; 3] = [
    reasons::QUOTA_EXCEEDED,
    reasons::INSUFFICIENT_CAPACITY,
    reasons::CREATE_REFUSED,
];

/// What every launch of a `Provider` carries, from its
/// `spec.connection.lambdaMicrovms`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// The region, the `providerID`'s.
    pub region: String,
    /// The role passed to each MicroVM; `None`: the guest has no AWS
    /// credentials.
    pub execution_role_arn: Option<String>,
    /// The customer-managed key for the payload and snapshots.
    pub kms_key_arn: Option<String>,
    /// When a MicroVM suspends itself; `None`: never on its own.
    pub idle_policy: Option<LambdaMicrovmsIdlePolicy>,
}

impl Target {
    /// Whether the service resumes a suspended MicroVM on its first request.
    #[must_use]
    pub fn auto_resume(&self) -> bool {
        self.idle_policy.as_ref().is_some_and(|p| p.auto_resume)
    }
}

impl Target {
    /// The target `provider` declares.
    ///
    /// # Errors
    /// [`Error::Invalid`] per [`checked_connection`].
    pub fn from_provider(provider: &Provider) -> Result<Self> {
        let lmvm = checked_connection(&provider.spec.connection)?;
        Ok(Self {
            region: lmvm.region.clone(),
            execution_role_arn: lmvm.execution_role_arn.clone(),
            kms_key_arn: lmvm.kms_key_arn.clone(),
            idle_policy: lmvm.idle_policy.clone(),
        })
    }
}

/// The service's idle policy for a `Provider`'s, for a machine that may live
/// `maximum_duration_seconds`. Every field is required on the wire, so an
/// unset `suspendedSeconds` is sent as the machine's maximum duration: it
/// may stay suspended for as long as it may live. Never 0, with which the
/// service ends an idle MicroVM instead of suspending it (measured).
#[must_use]
pub fn idle_policy(policy: &LambdaMicrovmsIdlePolicy, maximum_duration_seconds: u32) -> IdlePolicy {
    IdlePolicy {
        max_idle_duration_seconds: policy.max_idle_seconds,
        suspended_duration_seconds: policy.suspended_seconds.unwrap_or(maximum_duration_seconds),
        auto_resume_enabled: policy.auto_resume,
    }
}

/// The client token of the machine with `uid`: [`CLIENT_TOKEN_PREFIX`] and
/// the lowercase hex SHA-256 of the UID. Stable across retries, so a launch
/// whose response was lost returns the same MicroVM; distinct per machine,
/// since a UID is never reused.
#[must_use]
pub fn client_token_for(uid: &str) -> String {
    let digest = Sha256::digest(uid.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("{CLIENT_TOKEN_PREFIX}{hex}")
}

/// Why a machine whose `Provider` is `provider` must not be launched here, if
/// it must not: the `Provider` is not of class `lambda-microvms`.
#[must_use]
pub fn provider_class_refusal(provider: &Provider) -> Option<String> {
    let class = &provider.spec.provider_class_ref.name;
    if class == LAMBDA_MICROVMS_PROVIDER_CLASS {
        return None;
    }
    Some(format!(
        "Provider {} is of class {class:?}, not {LAMBDA_MICROVMS_PROVIDER_CLASS:?}; a \
         LambdaMicrovmMachine runs only on a lambda-microvms Provider",
        provider.name_any()
    ))
}

/// The `RunMicrovm` request for the machine with `uid` and `spec` under
/// `target`.
///
/// # Errors
/// [`banlieue_aws::Error::Invalid`] when the request breaks a rule the
/// service enforces ([`RunMicrovmRequest::validate`]).
pub fn run_request(
    target: &Target,
    uid: &str,
    spec: &LambdaMicrovmMachineSpec,
) -> banlieue_aws::Result<RunMicrovmRequest> {
    let request = RunMicrovmRequest {
        image_arn: spec.image_arn.clone(),
        image_version: Some(spec.image_version.clone()),
        client_token: client_token_for(uid),
        run_hook_payload: spec.run_hook_payload.clone(),
        maximum_duration_seconds: spec.maximum_duration_seconds,
        idle_policy: target
            .idle_policy
            .as_ref()
            .map(|p| idle_policy(p, spec.maximum_duration_seconds)),
        execution_role_arn: target.execution_role_arn.clone(),
        kms_key_identifier: target.kms_key_arn.clone(),
        ingress_network_connectors: Vec::new(),
        egress_network_connectors: spec
            .egress_network_connectors
            .iter()
            .map(|c| c.arn.clone())
            .collect(),
    };
    request.validate()?;
    Ok(request)
}

/// What one convergence pass decided.
#[derive(Clone, Debug, PartialEq)]
pub struct Pass {
    /// The status to apply.
    pub status: LambdaMicrovmMachineStatus,
    /// `spec.providerID` to set, once the MicroVM ID is known.
    pub provider_id: Option<String>,
    /// When to reconcile again.
    pub requeue: Duration,
}

/// The power state a MicroVM in `state` reads as: `PoweredOn` while
/// `RUNNING` (and `SUSPENDING`, until the checkpoint is taken), `Suspended`
/// while `SUSPENDED`; `None` otherwise.
#[must_use]
pub fn observed_power(state: &MicrovmState) -> Option<PowerState> {
    match state {
        MicrovmState::Running | MicrovmState::Suspending => Some(PowerState::PoweredOn),
        MicrovmState::Suspended => Some(PowerState::Suspended),
        _ => None,
    }
}

/// Whether `state` is `desired`. With `auto_resume` (the `Provider`'s idle
/// policy resumes a MicroVM on its first request), a `SUSPENDED` MicroVM is
/// at `PoweredOn`: the service suspended it for idleness and will resume it
/// itself, so banlieue does not undo the suspend (ADR-0169 Decision 8).
#[must_use]
pub fn at_desired_power(desired: &PowerState, state: &MicrovmState, auto_resume: bool) -> bool {
    match desired {
        PowerState::PoweredOn => {
            *state == MicrovmState::Running || (auto_resume && *state == MicrovmState::Suspended)
        }
        PowerState::Suspended => *state == MicrovmState::Suspended,
        PowerState::PoweredOff => false,
    }
}

/// A power change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerChange {
    /// `SuspendMicrovm`.
    Suspend,
    /// `ResumeMicrovm`.
    Resume,
}

/// The power change that moves `state` toward `desired`, if any. A MicroVM
/// in transition is left to finish, and with `auto_resume` a suspended one
/// is left for its first request to resume ([`at_desired_power`]).
#[must_use]
pub fn power_change(
    desired: &PowerState,
    state: &MicrovmState,
    auto_resume: bool,
) -> Option<PowerChange> {
    match (desired, state) {
        (PowerState::Suspended, MicrovmState::Running) => Some(PowerChange::Suspend),
        (PowerState::PoweredOn, MicrovmState::Suspended) if !auto_resume => {
            Some(PowerChange::Resume)
        }
        _ => None,
    }
}

/// Why `vm`, which is ending or ended, ended (ADR-0169 Decision 2), at
/// `now`, given whether it was ever seen `RUNNING`:
///
/// - `Expired` when it reached its maximum duration: ended at or after
///   `startedAt` plus the duration, or, not ended yet, `now` is past that;
/// - `RunHookFailed` when it was never seen `RUNNING` (`PENDING` straight
///   to terminating);
/// - `Failed` otherwise.
///
/// The service documents no reason code for an expiry, so its `stateReason`
/// is never read for this.
#[must_use]
pub fn termination_reason(
    vm: &Microvm,
    ever_running: bool,
    now: jiff::Timestamp,
) -> LambdaMicrovmTerminationReason {
    let expired_now = vm.terminated_at.is_none() && vm.expires_at().is_some_and(|at| now >= at);
    if vm.reached_maximum_duration() || expired_now {
        return LambdaMicrovmTerminationReason::Expired;
    }
    if !ever_running {
        return LambdaMicrovmTerminationReason::RunHookFailed;
    }
    LambdaMicrovmTerminationReason::Failed
}

/// The MicroVM's addresses: one `ExternalDNS`, its endpoint host.
#[must_use]
pub fn addresses(vm: &Microvm) -> Vec<MachineAddress> {
    if vm.endpoint.is_empty() {
        return Vec::new();
    }
    vec![MachineAddress {
        address_type: MachineAddressType::ExternalDNS,
        address: vm.endpoint.clone(),
    }]
}

/// Time left before a failed launch may be tried again: `Some` only while
/// `VMCreated` is `False` for a back-off reason, for this generation, and
/// younger than [`create_backoff`] of `status.createFailures`.
#[must_use]
pub fn create_backoff_remaining(
    status: &LambdaMicrovmMachineStatus,
    generation: i64,
    now: jiff::Timestamp,
) -> Option<Duration> {
    create_retry::create_backoff_remaining(
        &status.conditions,
        status.create_failures,
        &BACKOFF_REASONS,
        generation,
        now,
    )
}

/// The `VMCreated` reason for a launch the service refused; `None` for a
/// failure a retry may fix soon (throttling, a 5xx, the transport, the
/// credential), which is not counted as a failed create. No capacity is
/// [`reasons::INSUFFICIENT_CAPACITY`], never `ZoneUnavailable`: there is no
/// zone to skip.
#[must_use]
pub fn create_failure_reason(error: &AwsError) -> Option<&'static str> {
    match error.create_failure() {
        CreateFailureClass::ZoneUnavailable => Some(reasons::INSUFFICIENT_CAPACITY),
        class => class.reason(),
    }
}

/// Whether `id` could be a MicroVM ID: status is user-editable, so anything
/// else is never sent to the service.
fn is_recorded_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn cond(
    status: &mut LambdaMicrovmMachineStatus,
    type_: &str,
    state: &str,
    reason: &str,
    message: impl Into<String>,
    generation: i64,
) {
    set_condition(
        &mut status.conditions,
        type_,
        state,
        reason,
        message,
        generation,
    );
}

fn not_ready(
    status: &mut LambdaMicrovmMachineStatus,
    reason: &str,
    message: impl Into<String>,
    generation: i64,
) {
    cond(
        status,
        condition_types::READY,
        condition_status::FALSE,
        reason,
        message,
        generation,
    );
}

fn guest_ready(status: &mut LambdaMicrovmMachineStatus, generation: i64) {
    cond(
        status,
        condition_types::GUEST_READY,
        condition_status::TRUE,
        reasons::RUN_HOOK_SUCCEEDED,
        "the MicroVM reached RUNNING: its /run hook answered",
        generation,
    );
}

/// Sets `VMCreated`'s `lastTransitionTime` to `now`.
fn stamp_vm_created(status: &mut LambdaMicrovmMachineStatus, now: jiff::Timestamp) {
    if let Some(c) = status.conditions.iter_mut().find(|c| c.type_ == VM_CREATED) {
        c.last_transition_time = Time(now);
    }
}

/// Records a failed launch on `VMCreated` and `Ready`, counting it in
/// `createFailures`, and returns the pass that waits the back-off.
fn failed_launch(
    mut status: LambdaMicrovmMachineStatus,
    reason: &str,
    message: &str,
    generation: i64,
    now: jiff::Timestamp,
) -> Pass {
    warn!(reason, message, "MicroVM launch failed");
    create_retry::record_create_failure(
        &mut status.conditions,
        &mut status.create_failures,
        reason,
        message,
        generation,
        now,
    );
    let requeue = create_backoff(status.create_failures);
    Pass {
        status,
        provider_id: None,
        requeue,
    }
}

/// The pass after an AWS error: throttling waits the service's
/// `retryAfterSeconds` (or [`THROTTLED_REQUEUE`]), anything else
/// [`AWS_ERROR_REQUEUE`]. The status keeps everything known.
fn aws_error(
    mut status: LambdaMicrovmMachineStatus,
    error: &AwsError,
    provider_id: Option<String>,
    generation: i64,
) -> Pass {
    if error.is_throttled() {
        let wait = error.retry_after().unwrap_or(THROTTLED_REQUEUE);
        not_ready(
            &mut status,
            reasons::THROTTLED,
            format!(
                "Lambda MicroVMs throttled the call; retrying in {}s",
                wait.as_secs()
            ),
            generation,
        );
        return Pass {
            status,
            provider_id,
            requeue: wait,
        };
    }
    warn!(error = %error, "Lambda MicroVMs call failed");
    not_ready(
        &mut status,
        reasons::AWS_ERROR,
        error.status_message(),
        generation,
    );
    Pass {
        status,
        provider_id,
        requeue: AWS_ERROR_REQUEUE,
    }
}

/// Whether a launch stamped on `VMCreated` is recent enough that a
/// not-found read is still "not visible yet".
fn within_visibility_grace(status: &LambdaMicrovmMachineStatus, now: jiff::Timestamp) -> bool {
    status.initialization.provisioned != Some(true)
        && find_condition(&status.conditions, VM_CREATED)
            .filter(|c| c.status == condition_status::TRUE)
            .and_then(|c| Duration::try_from(now.duration_since(c.last_transition_time.0)).ok())
            .is_some_and(|age| age < VISIBILITY_GRACE)
}

/// Marks the machine terminated for `reason`, with `message`.
fn mark_terminated(
    status: &mut LambdaMicrovmMachineStatus,
    reason: LambdaMicrovmTerminationReason,
    message: &str,
    generation: i64,
) {
    status.termination_reason = Some(reason);
    status.addresses.clear();
    status.observed_power_state = None;
    cond(
        status,
        condition_types::GUEST_READY,
        condition_status::FALSE,
        reasons::MICROVM_TERMINATED,
        message,
        generation,
    );
    not_ready(status, reason.as_str(), message, generation);
}

/// Brings the service in line with `spec` and reports what was observed.
///
/// Never fails: an AWS error becomes a condition and a requeue interval, so
/// the status always says why the machine is where it is.
#[allow(clippy::too_many_arguments)]
pub async fn converge(
    api: &dyn LambdaMicrovmsApi,
    target: &Target,
    uid: &str,
    spec: &LambdaMicrovmMachineSpec,
    prior: Option<&LambdaMicrovmMachineStatus>,
    generation: i64,
    now: jiff::Timestamp,
    pacer: &LaunchPacer,
) -> Pass {
    let mut status = prior.cloned().unwrap_or_default();
    status.observed_generation = Some(generation);

    // A machine that ended is never relaunched in place (ADR-0169
    // Decision 2): its owner decides.
    if let Some(reason) = status.termination_reason {
        let provider_id = status
            .microvm_id
            .as_deref()
            .map(|id| lambda_microvm_provider_id(&target.region, id));
        debug!(reason = reason.as_str(), "the MicroVM ended; nothing to do");
        return Pass {
            status,
            provider_id,
            requeue: TERMINAL_REQUEUE,
        };
    }

    if let Some(bad) = status
        .microvm_id
        .as_deref()
        .filter(|id| !is_recorded_id(id))
    {
        warn!(
            microvm_id = bad,
            "dropping a recorded MicroVM ID that is not one"
        );
        status.microvm_id = None;
    }

    let Some(id) = status.microvm_id.clone() else {
        return launch(api, target, uid, spec, status, generation, now, pacer).await;
    };
    let provider_id = Some(lambda_microvm_provider_id(&target.region, &id));
    match api.get_microvm(&id).await {
        Ok(Some(vm)) => observe(api, target, spec, &vm, status, generation, now).await,
        Ok(None) => gone(status, &id, provider_id, generation, now),
        Err(e) => aws_error(status, &e, provider_id, generation),
    }
}

/// Launches the MicroVM. Called only when no ID is recorded.
#[allow(clippy::too_many_arguments)]
async fn launch(
    api: &dyn LambdaMicrovmsApi,
    target: &Target,
    uid: &str,
    spec: &LambdaMicrovmMachineSpec,
    mut status: LambdaMicrovmMachineStatus,
    generation: i64,
    now: jiff::Timestamp,
    pacer: &LaunchPacer,
) -> Pass {
    if let Err(why) = spec.validate() {
        not_ready(&mut status, reasons::INVALID_SPEC, why, generation);
        return Pass {
            status,
            provider_id: None,
            requeue: TERMINAL_REQUEUE,
        };
    }
    if let Some(wait) = create_backoff_remaining(&status, generation, now) {
        return Pass {
            status,
            provider_id: None,
            requeue: wait,
        };
    }
    let request = match run_request(target, uid, spec) {
        Ok(request) => request,
        Err(e) => {
            return failed_launch(
                status,
                reasons::CREATE_REFUSED,
                &e.status_message(),
                generation,
                now,
            );
        }
    };
    if let Some(wait) = pacer.reserve(Instant::now()) {
        not_ready(
            &mut status,
            reasons::AWAITING_LAUNCH_SLOT,
            "waiting for this provider's next launch slot (the account's RunMicrovm rate)",
            generation,
        );
        return Pass {
            status,
            provider_id: None,
            requeue: wait,
        };
    }
    info!(image_arn = %spec.image_arn, image_version = %spec.image_version, size = spec.size, "launching MicroVM");
    let vm = match api.run_microvm(&request).await {
        Ok(vm) => vm,
        Err(e) => {
            return match create_failure_reason(&e) {
                Some(reason) => failed_launch(status, reason, &e.status_message(), generation, now),
                None => aws_error(status, &e, None, generation),
            };
        }
    };
    info!(microvm_id = %vm.microvm_id, "RunMicrovm returned the MicroVM; recording it");
    status.microvm_id = Some(vm.microvm_id.clone());
    status.create_failures = 0;
    cond(
        &mut status,
        VM_CREATED,
        condition_status::TRUE,
        reasons::MICROVM_EXISTS,
        format!("MicroVM {} launched", vm.microvm_id),
        generation,
    );
    // The launch time: a not-found read is "not visible yet" for this long.
    stamp_vm_created(&mut status, now);
    observe(api, target, spec, &vm, status, generation, now).await
}

/// The recorded MicroVM reads as not found: not visible yet just after the
/// launch, else terminated and gone.
fn gone(
    mut status: LambdaMicrovmMachineStatus,
    id: &str,
    provider_id: Option<String>,
    generation: i64,
    now: jiff::Timestamp,
) -> Pass {
    if within_visibility_grace(&status, now) {
        not_ready(
            &mut status,
            reasons::CREATING,
            format!("MicroVM {id} was launched; the service does not show it yet"),
            generation,
        );
        return Pass {
            status,
            provider_id,
            requeue: FAST_POLL,
        };
    }
    let expired = status.expires_at.as_ref().is_some_and(|at| now >= at.0);
    let reason = if expired {
        LambdaMicrovmTerminationReason::Expired
    } else {
        LambdaMicrovmTerminationReason::Failed
    };
    warn!(
        microvm_id = id,
        reason = reason.as_str(),
        "the MicroVM is gone"
    );
    status.state = Some(MicrovmState::Terminated.as_str().to_string());
    mark_terminated(
        &mut status,
        reason,
        &format!("MicroVM {id} is terminated and gone; it is not relaunched"),
        generation,
    );
    Pass {
        status,
        provider_id,
        requeue: TERMINAL_REQUEUE,
    }
}

/// Folds a read of the recorded MicroVM into status, changing its power
/// state when it differs from `spec`.
async fn observe(
    api: &dyn LambdaMicrovmsApi,
    target: &Target,
    spec: &LambdaMicrovmMachineSpec,
    vm: &Microvm,
    mut status: LambdaMicrovmMachineStatus,
    generation: i64,
    now: jiff::Timestamp,
) -> Pass {
    let id = vm.microvm_id.clone();
    let provider_id = Some(lambda_microvm_provider_id(&target.region, &id));
    cond(
        &mut status,
        VM_CREATED,
        condition_status::TRUE,
        reasons::MICROVM_EXISTS,
        format!("MicroVM {id} exists"),
        generation,
    );
    status.create_failures = 0;
    status.state = Some(vm.state.as_str().to_string());
    status.state_reason.clone_from(&vm.state_reason);
    status.started_at = vm.started_at.map(Time);
    status.expires_at = vm.expires_at().map(Time);

    let ever_running = status.initialization.provisioned == Some(true);
    if vm.state.is_ending() {
        let reason = termination_reason(vm, ever_running, now);
        let message = format!(
            "MicroVM {id} is {}{}; it is not relaunched",
            vm.state,
            vm.state_reason
                .as_deref()
                .map(|r| format!(" ({r})"))
                .unwrap_or_default()
        );
        info!(microvm_id = %id, reason = reason.as_str(), "the MicroVM ended");
        mark_terminated(&mut status, reason, &message, generation);
        let requeue = if vm.state == MicrovmState::Terminated {
            TERMINAL_REQUEUE
        } else {
            FAST_POLL
        };
        return Pass {
            status,
            provider_id,
            requeue,
        };
    }

    status.addresses = addresses(vm);
    // Non-negotiable 6: provisioned once the service shows it RUNNING; a
    // suspend later does not un-provision it.
    let provisioned = ever_running
        || matches!(
            vm.state,
            MicrovmState::Running | MicrovmState::Suspending | MicrovmState::Suspended
        );
    status.initialization.provisioned = Some(provisioned);
    status.observed_power_state = observed_power(&vm.state);
    if provisioned {
        guest_ready(&mut status, generation);
    } else {
        cond(
            &mut status,
            condition_types::GUEST_READY,
            condition_status::FALSE,
            reasons::AWAITING_RUN_HOOK,
            format!("MicroVM {id} is {}; /run has not answered yet", vm.state),
            generation,
        );
    }

    if let MicrovmState::Other(state) = &vm.state {
        not_ready(
            &mut status,
            reasons::UNKNOWN_STATE,
            format!("MicroVM {id} is in state {state}, which this provider does not know"),
            generation,
        );
        return Pass {
            status,
            provider_id,
            requeue: STEADY_POLL,
        };
    }
    if !provisioned {
        not_ready(
            &mut status,
            reasons::MICROVM_PENDING,
            format!("MicroVM {id} is {}", vm.state),
            generation,
        );
        return Pass {
            status,
            provider_id,
            requeue: FAST_POLL,
        };
    }

    let auto_resume = target.auto_resume();
    let mut in_transition = vm.state == MicrovmState::Suspending;
    if let Some(change) = power_change(&spec.desired_power_state, &vm.state, auto_resume) {
        info!(microvm_id = %id, ?change, "changing power state");
        let changed = match change {
            PowerChange::Suspend => api.suspend_microvm(&id).await,
            PowerChange::Resume => api.resume_microvm(&id).await,
        };
        match changed {
            Ok(()) => {}
            // Already moving (a resume the idle policy started, a suspend
            // in flight): wait for it.
            Err(e) if e.is_conflict() => {
                debug!(microvm_id = %id, error = %e, "MicroVM in transition; reading it again soon");
            }
            Err(e) => return aws_error(status, &e, provider_id, generation),
        }
        in_transition = true;
    }

    if in_transition || !at_desired_power(&spec.desired_power_state, &vm.state, auto_resume) {
        not_ready(
            &mut status,
            reasons::AWAITING_POWER_STATE,
            format!(
                "MicroVM {id} is {}; want {:?}",
                vm.state, spec.desired_power_state
            ),
            generation,
        );
        return Pass {
            status,
            provider_id,
            requeue: FAST_POLL,
        };
    }
    cond(
        &mut status,
        condition_types::READY,
        condition_status::TRUE,
        reasons::MICROVM_READY,
        "MicroVM provisioned and at its desired power state",
        generation,
    );
    Pass {
        status,
        provider_id,
        requeue: STEADY_POLL,
    }
}

/// Where a deletion stands.
#[derive(Clone, Debug, PartialEq)]
pub enum Finalized {
    /// The MicroVM is terminated or gone (or none was ever recorded): remove
    /// the finalizer.
    Done,
    /// Waiting on the service; apply the status and come back after the
    /// interval.
    Waiting(Box<LambdaMicrovmMachineStatus>, Duration),
}

/// Terminates the recorded MicroVM and reports whether it is over. Already
/// terminated or gone is done; a fresh launch not visible yet is waited for.
/// A MicroVM banlieue terminates is recorded as `Deleted`, unless it had
/// already ended for another reason.
///
/// # Errors
/// An AWS error other than throttling (which waits): the finalizer must stay
/// until the MicroVM is really over.
pub async fn finalize(
    api: &dyn LambdaMicrovmsApi,
    prior: Option<&LambdaMicrovmMachineStatus>,
    now: jiff::Timestamp,
) -> banlieue_aws::Result<Finalized> {
    match finalize_pass(api, prior, now).await {
        Err(e) if e.is_throttled() => Ok(Finalized::Waiting(
            Box::new(prior.cloned().unwrap_or_default()),
            e.retry_after().unwrap_or(THROTTLED_REQUEUE),
        )),
        other => other,
    }
}

async fn finalize_pass(
    api: &dyn LambdaMicrovmsApi,
    prior: Option<&LambdaMicrovmMachineStatus>,
    now: jiff::Timestamp,
) -> banlieue_aws::Result<Finalized> {
    let mut status = prior.cloned().unwrap_or_default();
    let Some(id) = status.microvm_id.clone().filter(|id| is_recorded_id(id)) else {
        return Ok(Finalized::Done);
    };
    let Some(vm) = api.get_microvm(&id).await? else {
        if within_visibility_grace(&status, now) {
            debug!(microvm_id = %id, "the launched MicroVM is not visible yet; waiting to terminate it");
            return Ok(Finalized::Waiting(Box::new(status), DELETE_POLL));
        }
        debug!(microvm_id = %id, "the MicroVM is gone");
        return Ok(Finalized::Done);
    };
    status.state = Some(vm.state.as_str().to_string());
    match vm.state {
        MicrovmState::Terminated => return Ok(Finalized::Done),
        MicrovmState::Terminating => {}
        _ => {
            info!(microvm_id = %id, "terminating MicroVM");
            api.terminate_microvm(&id).await?;
            status
                .termination_reason
                .get_or_insert(LambdaMicrovmTerminationReason::Deleted);
        }
    }
    Ok(Finalized::Waiting(Box::new(status), DELETE_POLL))
}

/// The status for a machine this provider refuses to launch for `reason`,
/// with `message`.
#[must_use]
pub fn refused_status(
    prior: Option<&LambdaMicrovmMachineStatus>,
    reason: &str,
    message: &str,
    generation: i64,
) -> LambdaMicrovmMachineStatus {
    let mut status = prior.cloned().unwrap_or_default();
    status.observed_generation = Some(generation);
    not_ready(&mut status, reason, message, generation);
    status
}

/// Reconcile one `LambdaMicrovmMachine`.
///
/// # Errors
/// [`Error`] on Kubernetes API failure, a missing or invalid `Provider`, or
/// an AWS failure during deletion.
pub async fn reconcile(machine: Arc<LambdaMicrovmMachine>, ctx: Arc<Context>) -> Result<Action> {
    let namespace = machine
        .namespace()
        .ok_or(Error::Missing("LambdaMicrovmMachine.metadata.namespace"))?;
    let name = machine.name_any();
    let uid = machine
        .uid()
        .ok_or(Error::Missing("LambdaMicrovmMachine.metadata.uid"))?;
    let generation = machine.metadata.generation.unwrap_or(0);
    let deleting = machine.metadata.deletion_timestamp.is_some();
    let span = tracing::info_span!("reconcile", kind = "LambdaMicrovmMachine", %namespace, %name, generation);
    let _enter = span.enter();

    // A namespace the selector does not pick is not ours (ADR-0133); a
    // deleting machine is never skipped, or its MicroVM would be stranded.
    if let Some(action) = ctx.skip_unserved(&namespace, deleting) {
        return Ok(action);
    }
    // Another Provider's machine is its own workload's.
    if !ctx.serves_machine(&namespace, &machine.spec.provider_ref) {
        return Ok(Action::await_change());
    }

    let api: Api<LambdaMicrovmMachine> = Api::namespaced(ctx.client.clone(), &namespace);
    let recorded = machine
        .status
        .as_ref()
        .and_then(|s| s.microvm_id.as_deref())
        .is_some();
    // Nothing was ever launched: nothing to terminate, and no client needed.
    if deleting && !recorded {
        info!("finalizing a LambdaMicrovmMachine that never launched");
        remove_finalizer(&api, machine.as_ref(), MACHINE_FINALIZER).await?;
        return Ok(Action::await_change());
    }

    // The Provider is read from this provider's HOME namespace, never the
    // machine's (ADR-0133 Decision 5).
    let home = ctx.home_namespace(&namespace);
    let providers: Api<Provider> = Api::namespaced(ctx.client.clone(), home);
    let provider = providers.get(&machine.spec.provider_ref.name).await?;
    if !deleting && let Some(why) = provider_class_refusal(&provider) {
        warn!(%why, "refusing the machine");
        let status = refused_status(
            machine.status.as_ref(),
            reasons::WRONG_PROVIDER_CLASS,
            &why,
            generation,
        );
        patch_status(&api, &name, &status).await?;
        return Ok(Action::requeue(TERMINAL_REQUEUE));
    }
    let target = Target::from_provider(&provider)?;
    let lambda = ctx.lambda.build(&provider).await?;

    if deleting {
        info!("finalizing LambdaMicrovmMachine");
        return match finalize(
            lambda.as_ref(),
            machine.status.as_ref(),
            jiff::Timestamp::now(),
        )
        .await?
        {
            Finalized::Done => {
                remove_finalizer(&api, machine.as_ref(), MACHINE_FINALIZER).await?;
                Ok(Action::await_change())
            }
            Finalized::Waiting(status, after) => {
                patch_status(&api, &name, &status).await?;
                Ok(Action::requeue(after))
            }
        };
    }
    // Before any launch: a MicroVM must never exist without the finalizer
    // that terminates it.
    ensure_finalizer(&api, machine.as_ref(), MACHINE_FINALIZER).await?;

    let pass = converge(
        lambda.as_ref(),
        &target,
        &uid,
        &machine.spec,
        machine.status.as_ref(),
        generation,
        jiff::Timestamp::now(),
        &ctx.pacer,
    )
    .await;
    // The status first: it holds the MicroVM ID, the one record of a launch
    // the service accepted. The client token makes a lost one harmless.
    patch_status(&api, &name, &pass.status).await?;
    if let Some(id) = pass.provider_id.as_deref()
        && machine.spec.provider_id.as_deref() != Some(id)
    {
        apply_provider_id(&api, &name, FIELD_MANAGER_PROVIDER_LAMBDA_MICROVMS, id).await?;
    }
    Ok(Action::requeue(pass.requeue))
}

async fn patch_status(
    api: &Api<LambdaMicrovmMachine>,
    name: &str,
    status: &LambdaMicrovmMachineStatus,
) -> Result<()> {
    apply_status(
        api,
        name,
        FIELD_MANAGER_PROVIDER_LAMBDA_MICROVMS,
        status,
        true,
    )
    .await?;
    Ok(())
}

#[cfg(test)]
#[path = "machine_tests.rs"]
mod machine_tests;
