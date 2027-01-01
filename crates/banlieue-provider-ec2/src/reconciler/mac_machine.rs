// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The Mac part of the `EC2Machine` reconciler (ADR-0196 Decisions 3, 6
//! and 7, roadmap 28 phase D).
//!
//! A machine is a Mac when its instance type is an EC2 Mac type
//! ([`banlieue_aws::instance::is_mac_type`]: the family starts with `mac`,
//! as `mac2-m2.metal`), the same test the request builder uses to refuse a
//! Mac without a host. The `Provider` pass recognises Mac types by their
//! `arm64_mac` / `x86_64_mac` architecture instead; both name the same
//! types, and the machine reconcile has only the type name.
//!
//! # Getting a host, before a launch or a start
//!
//! [`host_for`] gives the machine a Dedicated Host in its own zone, in
//! these steps, one status patch apart so nothing is sent to EC2 that the
//! status does not already record:
//!
//! 1. With no `status.hostID` and no search under way (`HostAssigned`
//!    absent or `True`), the pass **arms** a new allocation attempt: it
//!    increments `status.hostAllocationAttempt`, sets `HostAssigned=False`
//!    (`AllocatingHost`) and returns. The attempt is part of the allocation's
//!    idempotency token, so it is written before any call that uses it.
//! 2. The next pass, finding `HostAssigned=False`, calls [`hosts::acquire`]
//!    under the `Provider`'s lock with the armed attempt. A response lost on
//!    the way back changes nothing, and the retry repeats the token and gets
//!    the same host. A wait (`HostScrubbing`, `AwaitingHost`) sent no token
//!    and keeps the attempt; an answer that spent it (a refusal, a host
//!    dropped) moves the number on in the same status write. A host given
//!    (free or allocated) is written to `status.hostID` with
//!    `HostAssigned=True`, and the pass returns again: the launch only ever
//!    names a host the status already names.
//! 3. A pass with `status.hostID` checks that the host is still this
//!    `Provider`'s ([`hosts::is_ours`] in a fresh `DescribeHosts`, or
//!    allocated by this process and not described yet); status is
//!    user-editable, and a host without this `Provider`'s tags is never
//!    used. A new host EC2 does not show `available` yet is waited for
//!    ([`NEW_HOST_WINDOW`]), never replaced. Then the caller launches (or
//!    starts) onto it.
//!
//! A host that refuses the launch or the start is given up only when
//! `DescribeHosts` shows why ([`after_refusal`]). An error code alone never
//! clears `status.hostID`: with room under `maxHosts`, the next pass would
//! allocate, and bill, another host where waiting would do.
//!
//! No Macs in the zone (`InsufficientHostCapacity`, the type not offered) is
//! [`ZONE_UNAVAILABLE`](super::ec2machine::reasons::ZONE_UNAVAILABLE) on a
//! machine not yet created, so the controller re-places it (ADR-0173); an
//! exhausted host quota is `QuotaExceeded`. A machine that was created is
//! never re-placed: it waits with `Ready=False`, reason `AwaitingHost`
//! (Decision 6).
//!
//! # Timing
//!
//! A Mac takes 6 to 20 minutes from launch (or start) to its console, so
//! polling it every [`FAST_POLL`](super::ec2machine::FAST_POLL) reads
//! nothing new: it is read every [`MAC_BOOT_POLL`] for [`MAC_BOOT_WINDOW`],
//! then every [`SLOW_POLL`](super::ec2machine::SLOW_POLL). A machine waiting
//! for a host is read every [`HOST_WAIT_REQUEUE`]: a scrub takes hours.

use std::collections::BTreeSet;
use std::time::Duration;

use banlieue_api::banlieue::Provider;
use banlieue_api::infrastructure::ec2_machine::host_conditions;
use banlieue_api::infrastructure::{EC2MachineSpec, EC2MachineStatus};
use banlieue_aws::host::{Host, HostState, is_host_id};
use banlieue_aws::instance::is_mac_type;
use banlieue_aws::{Ec2Api, Error as AwsError};
use banlieue_cloud::create_retry::{CreateFailure, CreateFailureClass};
use banlieue_provider_sdk::status::{condition_status, find_condition, set_condition};
use tracing::{info, warn};

use super::ec2machine::{FAST_POLL, SLOW_POLL, STEADY_REQUEUE, reasons};
use super::hosts::{
    self, HostCounts, HostLocks, HostOutcome, HostRequest, HostView, HostsFinalizer,
};
use crate::error::Error;

/// How long a Mac takes from launch, or start, to its console and SSH:
/// AWS gives 6 to 20 minutes, before any wait for a host.
pub const MAC_BOOT_WINDOW: Duration = Duration::from_secs(20 * 60);
/// How often a booting Mac is read inside [`MAC_BOOT_WINDOW`]: faster than
/// [`SLOW_POLL`], far slower than the 2 s a Linux guest gets, since a Mac's
/// first console line comes minutes after its launch.
pub const MAC_BOOT_POLL: Duration = Duration::from_secs(15);
/// How long after its allocation a `pending` host counts as one EC2 still
/// prepares, and is waited for. Later, `pending` means a scrub of up to
/// hours, and another host is chosen.
pub const NEW_HOST_WINDOW: Duration = Duration::from_secs(30 * 60);
/// How often a Mac waiting for a host (at the limit, or behind a scrub of
/// up to hours) is read again.
pub const HOST_WAIT_REQUEUE: Duration = Duration::from_secs(60);

/// What a Mac machine's pass needs to get a Dedicated Host (ADR-0196
/// Decision 3).
pub struct HostAccess<'a> {
    /// The leader's per-`Provider` host locks.
    pub locks: &'a HostLocks,
    /// The machine's `Provider`, as read for this pass.
    pub provider: &'a Provider,
    /// Puts the hosts finalizer on the `Provider` before an allocation.
    pub finalizer: &'a dyn HostsFinalizer,
    /// Every host ID live `EC2Machine`s name in `status.hostID`, listed
    /// before this pass.
    pub assigned: BTreeSet<String>,
}

impl std::fmt::Debug for HostAccess<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostAccess")
            .field("provider", &hosts::provider_key(self.provider))
            .field("assigned", &self.assigned)
            .finish_non_exhaustive()
    }
}

/// Whether `spec` asks for an EC2 Mac, which runs only on a Dedicated Host.
#[must_use]
pub fn is_mac(spec: &EC2MachineSpec) -> bool {
    is_mac_type(&spec.instance_type)
}

/// When to look at a booting Mac again: every [`MAC_BOOT_POLL`] while it was
/// launched (or started) less than [`MAC_BOOT_WINDOW`] ago, or when its
/// launch time is unknown; every [`SLOW_POLL`] after.
#[must_use]
pub fn mac_poll_interval(launched: Option<jiff::Timestamp>, now: jiff::Timestamp) -> Duration {
    let Some(launched) = launched else {
        return MAC_BOOT_POLL;
    };
    match Duration::try_from(now.duration_since(launched)) {
        Ok(age) if age >= MAC_BOOT_WINDOW => SLOW_POLL,
        _ => MAC_BOOT_POLL,
    }
}

/// What [`host_for`] decided.
#[derive(Debug)]
pub enum HostGate {
    /// Launch, or start, onto this host now.
    Use(String),
    /// Not yet: apply the status (already updated) and come back after this.
    /// `waiting` is the message for `Ready=False` (`AwaitingHost`) when the
    /// machine waits for a host, `None` while the steps above go on.
    Wait {
        /// When to come back.
        requeue: Duration,
        /// Why the machine is not ready, when it waits for a host.
        waiting: Option<String>,
    },
    /// EC2 refused a host for a reason that does not pass by itself: no
    /// Macs in the zone (`ZoneUnavailable`), the host quota
    /// (`QuotaExceeded`), or the policy (`CreateRefused`).
    Refused {
        /// The `VMCreated` reason for a machine not yet created.
        reason: &'static str,
        /// What EC2 said.
        message: String,
    },
    /// An AWS failure that may pass (throttling, a 5xx, the transport).
    Aws(AwsError),
    /// Anything else (the API server, while adding the finalizer).
    Failed(String),
}

fn host_condition(
    status: &mut EC2MachineStatus,
    state: &str,
    reason: &str,
    message: impl Into<String>,
    generation: i64,
) {
    set_condition(
        &mut status.conditions,
        host_conditions::HOST_ASSIGNED,
        state,
        reason,
        message,
        generation,
    );
}

/// Whether an allocation attempt is armed: `HostAssigned=False` means an
/// earlier pass wrote `hostAllocationAttempt` for this search, and every
/// path that spends the attempt's token moves the number on in the same
/// status write. `True` or absent means the last search ended, so a new one
/// needs a new number.
fn armed(status: &EC2MachineStatus) -> bool {
    find_condition(&status.conditions, host_conditions::HOST_ASSIGNED)
        .is_some_and(|c| c.status == condition_status::FALSE)
}

/// Moves `hostAllocationAttempt` on, after its token was spent (EC2
/// answered it) or might have been: the next allocation is a new request.
fn next_attempt(status: &mut EC2MachineStatus) {
    status.host_allocation_attempt = status.host_allocation_attempt.saturating_add(1);
}

/// Records that the machine's host cannot take its instance (taken,
/// scrubbing, released, of another type or zone): `status.hostID` is
/// cleared, and the next pass arms a new attempt and finds another host in
/// the zone.
pub fn drop_host(status: &mut EC2MachineStatus, why: &str, generation: i64) {
    let Some(host_id) = status.host_id.take() else {
        return;
    };
    warn!(host = %host_id, why, "the machine's Dedicated Host cannot be used; choosing another");
    // The host may have come from this attempt's allocation: asking again
    // with its token would get the same host back.
    next_attempt(status);
    host_condition(
        status,
        condition_status::FALSE,
        host_conditions::REASON_AWAITING,
        format!("host {host_id} cannot be used ({why}); choosing another in the zone"),
        generation,
    );
}

/// A stopped Mac that is to stay off gives its host back (ADR-0196
/// Decision 6): `status.hostID` is cleared and `HostAssigned` removed, so
/// the `Provider` pass may release the host once its 24 hours are over.
pub fn park(status: &mut EC2MachineStatus) {
    if let Some(host_id) = status.host_id.take() {
        info!(host = %host_id, "the Mac is stopped; its Dedicated Host is free again");
    }
    status
        .conditions
        .retain(|c| c.type_ != host_conditions::HOST_ASSIGNED);
}

/// Records `host_id`, the host the instance is on, as the machine's: an
/// adopted instance, or one whose status write was lost.
pub fn record_running_host(status: &mut EC2MachineStatus, host_id: &str, generation: i64) {
    if status.host_id.as_deref() == Some(host_id) {
        return;
    }
    info!(host = %host_id, "recording the Dedicated Host the instance runs on");
    status.host_id = Some(host_id.to_string());
    host_condition(
        status,
        condition_status::TRUE,
        host_conditions::REASON_ASSIGNED,
        format!("the instance runs on host {host_id}"),
        generation,
    );
}

/// What the stored host turned out to be.
enum Stored {
    /// Still this `Provider`'s: use it.
    Ours,
    /// This `Provider`'s and new, but EC2 does not list it yet or still
    /// shows it `pending`: keep it, and wait. Dropping it would allocate, and
    /// bill, a second host for one machine.
    Preparing,
    /// Not this `Provider`'s, released, or not able to take an instance now:
    /// drop it.
    Gone(String),
}

/// What `view` says of the stored `host_id` for a machine with `spec` at
/// `now`. Pure.
fn stored_in(
    view: &HostView,
    host_id: &str,
    spec: &EC2MachineSpec,
    now: jiff::Timestamp,
) -> Stored {
    if view.unseen.contains_key(host_id) {
        return Stored::Preparing;
    }
    let Some(host) = view.hosts.iter().find(|h| h.host_id == host_id) else {
        return Stored::Gone("not this Provider's, or released".to_string());
    };
    // Waiting changes neither of these, and no launch on it would be taken.
    if !host.zone_name.is_empty() && host.zone_name != spec.zone {
        return Stored::Gone(format!("it is in {}, not {}", host.zone_name, spec.zone));
    }
    if !hosts::takes_type(host, &spec.instance_type) {
        return Stored::Gone(format!(
            "it takes {}, not {}",
            host.instance_type, spec.instance_type
        ));
    }
    match host.state {
        HostState::Available => Stored::Ours,
        HostState::Pending | HostState::Configuring if is_new(host, now) => Stored::Preparing,
        _ => Stored::Gone(format!("it is {}", host.state.as_str())),
    }
}

/// Whether `host` was allocated less than [`NEW_HOST_WINDOW`] ago.
fn is_new(host: &Host, now: jiff::Timestamp) -> bool {
    host.allocation_time
        .and_then(|at| Duration::try_from(now.duration_since(at)).ok())
        .is_some_and(|age| age < NEW_HOST_WINDOW)
}

/// The `Provider`'s hosts now, read under its lock.
async fn current_view(
    api: &dyn Ec2Api,
    access: &HostAccess<'_>,
    now: jiff::Timestamp,
) -> Result<HostView, Error> {
    let lock = access
        .locks
        .for_provider(&hosts::provider_key(access.provider));
    let mut ledger = lock.lock().await;
    hosts::read_view(
        api,
        access.provider,
        access.assigned.clone(),
        &mut ledger,
        now,
    )
    .await
}

/// Whether the stored `host_id` is still this `Provider`'s.
async fn check_stored(
    api: &dyn Ec2Api,
    access: &HostAccess<'_>,
    host_id: &str,
    spec: &EC2MachineSpec,
    now: jiff::Timestamp,
) -> Result<Stored, Error> {
    if !is_host_id(host_id) {
        return Ok(Stored::Gone("not a host ID".to_string()));
    }
    let view = current_view(api, access, now).await?;
    Ok(stored_in(&view, host_id, spec, now))
}

/// Why `view` shows that `host_id` will not take the machine's instance:
/// [`stored_in`]'s reasons, or an instance on it other than `instance_id`
/// (the machine's own, when it has one). `None` when nothing there explains
/// a refusal, so waiting may do. Pure.
fn refusal_shown(
    view: &HostView,
    host_id: &str,
    spec: &EC2MachineSpec,
    instance_id: Option<&str>,
    now: jiff::Timestamp,
) -> Option<String> {
    if let Stored::Gone(why) = stored_in(view, host_id, spec, now) {
        return Some(why);
    }
    view.hosts
        .iter()
        .find(|h| h.host_id == host_id)?
        .instance_ids
        .iter()
        .find(|id| Some(id.as_str()) != instance_id)
        .map(|id| format!("instance {id} is on it"))
}

/// What to do after EC2 refused the host in `status.hostID` for a launch
/// (`instance_id` `None`) or a start: when to come back, and the message for
/// `Ready=False` (`AwaitingHost`).
///
/// The hosts are read again, and the host is given up ([`drop_host`]) only
/// when they show that it cannot take the instance. Otherwise it is kept and
/// tried again every [`MAC_BOOT_POLL`]: a host given up on the error code
/// alone could turn `pending` a moment later, and the next pass would
/// allocate, and bill, a second one. Hosts that cannot be read give nothing
/// up either; the next pass reads them again.
#[allow(clippy::too_many_arguments)]
pub async fn after_refusal(
    api: &dyn Ec2Api,
    access: Option<&HostAccess<'_>>,
    spec: &EC2MachineSpec,
    status: &mut EC2MachineStatus,
    instance_id: Option<&str>,
    error: &AwsError,
    generation: i64,
    now: jiff::Timestamp,
) -> (Duration, String) {
    let said = error.status_message();
    let (Some(host_id), Some(access)) = (status.host_id.clone(), access) else {
        return (MAC_BOOT_POLL, said);
    };
    let shown = match current_view(api, access, now).await {
        Ok(view) => refusal_shown(&view, &host_id, spec, instance_id, now),
        Err(e) => {
            warn!(host = %host_id, error = %e, "hosts not read after a refusal; keeping the host");
            None
        }
    };
    let Some(why) = shown else {
        warn!(host = %host_id, error = %error, "the Dedicated Host refused the instance; keeping it and trying again");
        return (
            MAC_BOOT_POLL,
            format!(
                "host {host_id} did not take the instance ({said}); keeping it and trying again"
            ),
        );
    };
    drop_host(status, &format!("{why}; {said}"), generation);
    (
        FAST_POLL,
        format!("host {host_id} cannot take the instance ({why}; {said}); choosing another"),
    )
}

fn counts_note(counts: &HostCounts) -> String {
    format!(
        "{} in use, {} being scrubbed, {} held",
        counts.in_use,
        counts.scrubbing,
        counts.held()
    )
}

/// The gate for a crate error from [`hosts::acquire`] or the host check.
fn gate_for_error(error: Error, status: &mut EC2MachineStatus, generation: i64) -> HostGate {
    let aws = match error {
        Error::Aws(aws) => aws,
        other => return HostGate::Failed(other.status_message()),
    };
    let reason = match aws.create_failure() {
        CreateFailureClass::Transient => return HostGate::Aws(aws),
        CreateFailureClass::ZoneUnavailable => reasons::ZONE_UNAVAILABLE,
        CreateFailureClass::QuotaExceeded => reasons::QUOTA_EXCEEDED,
        CreateFailureClass::Refused => reasons::CREATE_REFUSED,
    };
    // EC2 answered, so the attempt's token is spent: the next try uses a
    // new number, written with this status.
    next_attempt(status);
    let message = aws.status_message();
    host_condition(
        status,
        condition_status::FALSE,
        host_conditions::REASON_AWAITING,
        format!("no Dedicated Host: {message}"),
        generation,
    );
    HostGate::Refused { reason, message }
}

/// Gives the Mac machine `uid` with `spec` a Dedicated Host in `spec.zone`,
/// its own zone, which its disk cannot leave (module docs). `access` `None` (a pass that cannot reach the hosts)
/// is refused. Never fails: everything is in the [`HostGate`] and `status`.
pub async fn host_for(
    api: &dyn Ec2Api,
    access: Option<&HostAccess<'_>>,
    uid: &str,
    spec: &EC2MachineSpec,
    status: &mut EC2MachineStatus,
    generation: i64,
    now: jiff::Timestamp,
) -> HostGate {
    let zone = spec.zone.as_str();
    let Some(access) = access else {
        return HostGate::Refused {
            reason: reasons::CREATE_REFUSED,
            message: "a Mac instance needs a Dedicated Host, and this pass cannot reach the Provider's hosts".to_string(),
        };
    };
    if let Some(host_id) = status.host_id.clone() {
        match check_stored(api, access, &host_id, spec, now).await {
            Ok(Stored::Ours) => return HostGate::Use(host_id),
            Ok(Stored::Preparing) => {
                return HostGate::Wait {
                    requeue: MAC_BOOT_POLL,
                    waiting: Some(format!("host {host_id} is new and not available yet")),
                };
            }
            Ok(Stored::Gone(why)) => {
                // The new attempt is written before any call uses it.
                drop_host(status, &why, generation);
                return HostGate::Wait {
                    requeue: FAST_POLL,
                    waiting: None,
                };
            }
            Err(e) => return gate_for_error(e, status, generation),
        }
    }
    if !armed(status) {
        next_attempt(status);
        host_condition(
            status,
            condition_status::FALSE,
            host_conditions::REASON_ALLOCATING,
            format!(
                "finding a Dedicated Host in {zone} (attempt {})",
                status.host_allocation_attempt
            ),
            generation,
        );
        return HostGate::Wait {
            requeue: FAST_POLL,
            waiting: None,
        };
    }
    let request = HostRequest {
        machine_uid: uid.to_string(),
        zone: zone.to_string(),
        instance_type: spec.instance_type.clone(),
        attempt: status.host_allocation_attempt,
    };
    let outcome = match hosts::acquire(
        access.locks,
        api,
        access.provider,
        access.finalizer,
        access.assigned.clone(),
        &request,
        now,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(e) => return gate_for_error(e, status, generation),
    };
    let (reason, message, requeue) = match outcome {
        HostOutcome::Assigned(host_id) | HostOutcome::Allocated(host_id) => {
            info!(host = %host_id, zone, "assigned a Dedicated Host to the machine");
            host_condition(
                status,
                condition_status::TRUE,
                host_conditions::REASON_ASSIGNED,
                format!("host {host_id} in {zone}"),
                generation,
            );
            status.host_id = Some(host_id);
            // hostID is written before the launch or start names it.
            return HostGate::Wait {
                requeue: FAST_POLL,
                waiting: None,
            };
        }
        HostOutcome::AwaitingScrub(counts) => (
            host_conditions::REASON_SCRUBBING,
            format!(
                "at the Provider's host limit; a host in {zone} is being scrubbed ({})",
                counts_note(&counts)
            ),
            HOST_WAIT_REQUEUE,
        ),
        HostOutcome::AwaitingHost(counts) => (
            host_conditions::REASON_AWAITING,
            format!(
                "at the Provider's host limit, and no {} host in {zone} is free ({})",
                spec.instance_type,
                counts_note(&counts)
            ),
            HOST_WAIT_REQUEUE,
        ),
        HostOutcome::Disabled => (
            host_conditions::REASON_AWAITING,
            "the Provider allows no Dedicated Host (spec.connection.ec2.maxHosts is unset or 0)"
                .to_string(),
            STEADY_REQUEUE,
        ),
        HostOutcome::ProviderDeleting => (
            host_conditions::REASON_AWAITING,
            "the Provider is being deleted; no new Dedicated Host".to_string(),
            STEADY_REQUEUE,
        ),
    };
    host_condition(
        status,
        condition_status::FALSE,
        reason,
        &message,
        generation,
    );
    HostGate::Wait {
        requeue,
        waiting: Some(message),
    }
}

#[cfg(test)]
#[path = "mac_machine_tests.rs"]
mod mac_machine_tests;
