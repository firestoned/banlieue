// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `EC2Machine` reconciler: a scheduled VM becomes a hardened EC2 instance
//! (ADR-0174 Decision 3).
//!
//! ```text
//! describe the stored instance, or adopt one by tag, or RunInstances
//!   ->  observe state, address, zone  ->  GuestReady from the console
//!   ->  IMDS off  ->  EK public keys  ->  power  ->  patch status
//! ```
//!
//! The decisions live in [`converge`] and [`finalize`], which take
//! `&dyn Ec2Api` and no Kubernetes client, so the whole lifecycle is
//! unit-tested against `FakeEc2`. [`reconcile`] only wires them to the API
//! server.
//!
//! # Never blocking on EC2
//!
//! EC2 has no operation handles: `RunInstances`, `StopInstances`,
//! `StartInstances` and `TerminateInstances` return at once. A create stores
//! the instance ID in `status.instanceId` and returns; later reconciles
//! describe it. A booting instance is requeued on ADR-0043 Decision 8's
//! cadence: every [`FAST_POLL`] for [`FAST_POLL_WINDOW`] after its launch,
//! then every [`SLOW_POLL`] (the serial console refreshes about every 30 s).
//!
//! # Idempotent create and adoption
//!
//! The create's `ClientToken` is derived from the object's UID and its zone
//! ([`client_token_for`]): a retry in the same zone returns the same
//! instance, so a create whose response (or status patch) was lost makes no
//! second instance. Before any create the instance is also looked up by its
//! `banlieue-owner-uid` tag and adopted (ADR-0158 Decision 4). EC2 is
//! eventually consistent: an ID `RunInstances` just returned may describe as
//! not found for a few seconds, which reads as "not visible yet", never as
//! gone (ADR-0174 Decision 2).
//!
//! An instance ID is never evidence of ownership; the `banlieue-owner-uid`
//! tag is. A stored ID whose instance carries another owner's tag, or none,
//! is dropped and reported (`ForeignResource`), never observed, powered or
//! terminated.
//!
//! # Hardening and the `Provider`'s settings
//!
//! Every instance is IMDSv2-only with a hop limit of 1, an encrypted root
//! volume deleted with it, no public IP and no instance profile
//! ([`RunInstancesRequest`] adds these and has no field to remove them). The
//! `Provider`'s extra tags go on the instance, its volume and its interface
//! beside the ownership tags (which always win), and its KMS key encrypts
//! the root volume. Both are read from the `Provider` at create time, so
//! whoever writes the `EC2Machine` cannot drop them; `spec.kmsKeyId` applies
//! only when the `Provider` names none.
//!
//! # After the guest is ready
//!
//! - `GuestReady` is the image's line on the serial console naming **this**
//!   instance (ADR-0175); a line naming another instance is reported and
//!   never taken. `status.guestInstalled` is sticky (ADR-0043 Decision 5).
//! - IMDS is then turned off, once (`status.imdsDisabled`), and never back
//!   on (ADR-0174 Decision 3).
//! - With `tpmEnabled`, the NitroTPM's RSA-2048 and ECC P-384 endorsement
//!   public keys are read host-side and published as PEM (ADR-0167). EC2 can
//!   answer not found for an instance that just reached `running`: that is
//!   "not yet", read again soon.
//!
//! # Nitro Enclaves
//!
//! An `EC2Machine` with `enclaveEnabled` is launched with
//! `EnclaveOptions.Enabled` and its user data wrapped in the enclave request
//! envelope ([`crate::enclave_envelope`], ADR-0187 Decision 1, ADR-0197
//! Decision 1). `status.enclaveEnabled` is read back from every
//! `DescribeInstances`, never assumed, and an instance tagged as this
//! machine's whose enclave option is not the spec's is not adopted
//! (`EnclaveMismatch`). For such a machine the console is read on every pass,
//! including after `GuestReady`, at the cadence the machine already has
//! ([`STEADY_REQUEUE`] once settled): the latest enclave line naming this
//! instance sets `EnclaveRunning` ([`crate::enclave_console`], ADR-0197
//! Decision 3). `GuestReady` stays sticky.
//!
//! # Conditions
//!
//! - `Ready`: the instance exists, has run, and is at its desired power
//!   state.
//! - `GuestReady`: the console ready line (above).
//! - `EnclaveRunning` (enclave machines only, absent until the guest first
//!   reports): `True` with reason `EnclaveRunning`, or `False` with reason
//!   `EnclaveStopped` and the guest's word in the message.
//! - `VMCreated`: `True` once `RunInstances` returned or an instance was
//!   adopted. `False` after a refused create; its `lastTransitionTime` is the
//!   time of the latest failure and the create is not retried for
//!   [`create_backoff`] of `status.createFailures` (5 minutes, doubling to an
//!   hour) unless the spec changes (ADR-0173 Decision 5).
//!
//! # A zone that refuses the instance
//!
//! `InsufficientInstanceCapacity` and `Unsupported` (the type not offered in
//! the zone) are `VMCreated=False` with reason `ZoneUnavailable`, the
//! contract in `banlieue_api::common::allocation`. The provider never moves
//! the machine: the controller reads that condition and re-places it in
//! another zone when its placement allows, deleting this object (ADR-0173).
//! When it cannot, this object stays and the create is retried here after
//! the back-off.
//!
//! In the same pass the refusal is recorded on the `Provider`'s
//! `status.zoneSkips` ([`crate::reconciler::zone_skip`], ADR-0178 Decision
//! 2), so every other machine of the type avoids the zone for the skip's
//! lifetime, as on Azure.
//!
//! # Deletion and leftover volumes
//!
//! The finalizer terminates every instance tagged with the machine's UID
//! and waits for each to be terminated or gone. Only then does it look for
//! volumes tagged with the machine's UID (ADR-0174 Decision 3, ADR-0158
//! Decision 6): the root volume normally goes with its instance
//! (`DeleteOnTermination`), but anything left `available` (or `error`) is
//! deleted, and one still `in-use`, `creating` or `deleting` is waited on
//! by requeueing ([`DELETE_POLL`]), never by blocking a worker. A volume is touched only when
//! **all** of banlieue's ownership tags name this machine: its UID, the
//! `EC2Machine` kind and this `Provider`. A volume already gone when deleted
//! is success. The finalizer is removed only once no such volume remains.
//!
//! # Mac instances
//!
//! A machine whose instance type is an EC2 Mac ([`mac_machine`]) runs only
//! on a Dedicated Host the `Provider` holds (ADR-0196). Before its launch it
//! gets one in its zone, written to `status.hostID` first
//! ([`mac_machine::host_for`]), and it is launched onto that host by ID with
//! a client token that covers the UID, the zone and the host
//! ([`client_token_for_host`]). The lookup by ownership tag still runs
//! first, so a lost launch response is adopted, never launched twice.
//! `PoweredOff` stops it and, once `stopped`, clears `hostID`; `PoweredOn`
//! gets a host in the same zone, points the instance at it with
//! `ModifyInstancePlacement` and starts it, or waits with `Ready=False`,
//! reason `AwaitingHost`. A Mac is read on its own, slower cadence
//! ([`mac_machine::mac_poll_interval`]).
//!
//! # An instance that ends outside banlieue
//!
//! An instance terminated by someone else is reported (`Ready=False`,
//! `InstanceTerminated`) and not replaced: its client token would return the
//! terminated instance for a while, and its disk is gone anyway. Deleting
//! the `EC2Machine` (or the pool replacing its member) is the recovery.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use banlieue_api::aws::is_instance_id;
use banlieue_api::banlieue::Provider;
use banlieue_api::common::{
    MachineAddress, MachineAddressType, PowerState, allocation, condition_reasons, condition_types,
};
use banlieue_api::infrastructure::ec2_machine::host_conditions;
use banlieue_api::infrastructure::{
    EC2Machine, EC2MachineSpec, EC2MachineStatus, Ec2VolumeType, ec2_provider_id,
};
use banlieue_aws::console::{ReadyState, ready_state};
use banlieue_aws::instance::{
    EkKeyType, RunInstancesRequest, VolumeType, client_token_for, client_token_for_host,
};
use banlieue_aws::tags::{
    OwnershipTags, ResourceTags, TAG_OWNER_KIND, TAG_OWNER_UID, TAG_PROVIDER, owned_by,
};
use banlieue_aws::types::{Instance, InstanceState, to_pem_spki};
use banlieue_aws::volume::{Volume, VolumeState};
use banlieue_aws::{Ec2Api, Error as AwsError};
use banlieue_cloud::create_retry::{self, CreateFailure, publish_zone_skip};
pub use banlieue_cloud::create_retry::{
    CREATE_RETRY_BACKOFF, CREATE_RETRY_BACKOFF_FACTOR, CREATE_RETRY_BACKOFF_MAX, create_backoff,
};
use banlieue_cloud::tags::describe_owner;
use banlieue_provider_sdk::finalizer::{ensure_finalizer, remove_finalizer};
use banlieue_provider_sdk::ssa::{FIELD_MANAGER_PROVIDER_EC2, apply_provider_id, apply_status};
use banlieue_provider_sdk::status::{condition_status, find_condition, set_condition};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use kube::{ResourceExt, api::Api, runtime::controller::Action};
use tracing::{debug, info, warn};

use crate::client::checked_ec2_connection;
use crate::context::Context;
use crate::enclave_console::{EnclaveReport, latest_enclave_report};
use crate::enclave_envelope::launch_user_data;
use crate::error::{Error, Result};
use crate::reconciler::hosts::ProviderFinalizer;
use crate::reconciler::instances::{OWNER_KIND, owned_instances};
use crate::reconciler::mac_machine::{self, HostAccess, HostGate};
use crate::reconciler::provider::assigned_host_ids;
use crate::reconciler::zone_skip::{FIELD_MANAGER_ZONE_SKIPS, zone_refusal};

/// The log line of an adoption by ownership tag, the one record that an
/// instance was found by its tag rather than returned by the client token.
/// `tests/e2e_orphan.rs` reads it.
pub const LOG_ADOPTING: &str = "adopting the instance tagged with this machine";
/// Finalizer holding an `EC2Machine` until its instances are terminated and
/// its volumes deleted.
pub const MACHINE_FINALIZER: &str = "banlieue.io/ec2machine";
/// Condition type: the instance exists (or why creating it failed). The
/// controller reads it (ADR-0173).
pub const VM_CREATED: &str = allocation::VM_CREATED;
/// How soon a booting instance is read again (ADR-0043 Decision 8).
pub const FAST_POLL: Duration = Duration::from_secs(2);
/// How long after a launch or start the fast cadence lasts: longer than the
/// measured create-to-ready times of a pre-laid image (49.9 s) and of the
/// first unsealed images (144 to 156 s), ADR-0174 finding 9.
pub const FAST_POLL_WINDOW: Duration = Duration::from_secs(180);
/// The cadence past [`FAST_POLL_WINDOW`]: the serial console refreshes about
/// every 30 s (ADR-0174 finding 6), so polling faster sees nothing new.
pub const SLOW_POLL: Duration = Duration::from_secs(30);
/// How soon a terminating instance is read again during deletion.
pub const DELETE_POLL: Duration = Duration::from_secs(10);
/// How often a settled instance is observed again.
pub const STEADY_REQUEUE: Duration = Duration::from_secs(300);
/// After EC2 throttled a call: the client has already retried it with
/// jittered back-off (`banlieue_aws::retry`), so the next pass waits longer.
pub const THROTTLED_REQUEUE: Duration = Duration::from_secs(30);
/// After an AWS failure that may pass (a 5xx, the transport, the credential).
/// Not the SDK's short error requeue: a refused credential would otherwise
/// send the ServiceAccount token to STS every few seconds per machine.
pub const AWS_ERROR_REQUEUE: Duration = Duration::from_secs(30);
/// How long after `RunInstances` returned an instance ID that describes as
/// not found is still "not visible yet" rather than gone, during deletion.
/// EC2's read delay is seconds (ADR-0174 Decision 2).
pub const VISIBILITY_GRACE: Duration = Duration::from_secs(300);

/// Stable `reason` strings on `Ready`, `GuestReady` and `VMCreated`.
pub mod reasons {
    /// The instance is running (or stopped, as desired).
    pub const INSTANCE_READY: &str = "InstanceReady";
    /// The instance exists.
    pub const INSTANCE_EXISTS: &str = "InstanceExists";
    /// `spec.validate()` refused the spec; nothing was sent to EC2.
    pub const INVALID_SPEC: &str = "InvalidSpec";
    /// `RunInstances` returned the instance; it is not visible yet.
    pub const CREATING: &str = "Creating";
    /// The instance is `pending`.
    pub const INSTANCE_PENDING: &str = "InstancePending";
    /// No capacity, or the type not offered, in this zone (ADR-0173): the
    /// controller re-places it elsewhere when it can.
    pub const ZONE_UNAVAILABLE: &str = banlieue_cloud::create_retry::reasons::ZONE_UNAVAILABLE;
    /// The account's vCPU or instance quota would be exceeded.
    pub const QUOTA_EXCEEDED: &str = banlieue_cloud::create_retry::reasons::QUOTA_EXCEEDED;
    /// EC2 or the role's policy refused the create for another reason.
    pub const CREATE_REFUSED: &str = banlieue_cloud::create_retry::reasons::CREATE_REFUSED;
    /// The stored instance ID names an instance not tagged as this machine's.
    pub const FOREIGN_RESOURCE: &str = "ForeignResource";
    /// EC2 throttled the call.
    pub const THROTTLED: &str = "Throttled";
    /// EC2 or STS failed or was unreachable.
    pub const AWS_ERROR: &str = "AwsError";
    /// The instance was terminated outside banlieue.
    pub const INSTANCE_TERMINATED: &str = "InstanceTerminated";
    /// Not yet at the desired power state.
    pub const AWAITING_POWER_STATE: &str = "AwaitingPowerState";
    /// `GuestReady=True`: the console carries this instance's ready line.
    pub const GUEST_REPORTED_READY: &str = "GuestReportedReady";
    /// `GuestReady=True` on a Mac: EC2's instance status check passes. Weaker
    /// than a ready line: the guest booted and answers on the network, not
    /// that its user data ran (ADR-0196 Decision 7).
    pub const INSTANCE_REACHABLE: &str = "InstanceReachable";
    /// `GuestReady=False`: no ready line yet, or on a Mac no passing status
    /// check yet.
    pub const AWAITING_GUEST: &str = "AwaitingGuest";
    /// `GuestReady=False`: a ready line names another instance, which is
    /// never taken as this one's.
    pub const READY_LINE_MISMATCH: &str = "ReadyLineMismatch";
    /// `VMCreated=False`: an instance tagged as this machine's was launched
    /// with Nitro Enclaves on while the spec has them off, or the reverse
    /// (ADR-0187 Decision 1). It is not adopted.
    pub const ENCLAVE_MISMATCH: &str = "EnclaveMismatch";
    /// `EnclaveRunning=True`: the guest's latest enclave line says it runs
    /// (ADR-0197 Decision 3).
    pub const ENCLAVE_RUNNING: &str = super::condition_reasons::ENCLAVE_RUNNING;
    /// `EnclaveRunning=False`: the guest's latest enclave line says it
    /// stopped; the message carries the guest's word (ADR-0197 Decision 3).
    pub const ENCLAVE_STOPPED: &str = super::condition_reasons::ENCLAVE_STOPPED;
}

/// Reasons after which a create waits for [`create_backoff`].
const BACKOFF_REASONS: [&str; 5] = [
    reasons::ZONE_UNAVAILABLE,
    reasons::QUOTA_EXCEEDED,
    reasons::CREATE_REFUSED,
    reasons::FOREIGN_RESOURCE,
    reasons::ENCLAVE_MISMATCH,
];

/// What a `Provider` puts on every instance it creates, from its
/// `spec.connection.ec2`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// The `Provider`'s namespace.
    pub provider_namespace: String,
    /// The `Provider`'s name.
    pub provider_name: String,
    /// Extra tags on every instance, volume and interface, beside the
    /// ownership tags.
    pub extra_tags: BTreeMap<String, String>,
    /// The KMS key for every root volume; the account's default EBS key when
    /// `None` (and `spec.kmsKeyId` is unset).
    pub kms_key_id: Option<String>,
}

impl Target {
    /// The target `provider` declares.
    ///
    /// # Errors
    /// [`Error::Invalid`] per [`checked_ec2_connection`].
    pub fn from_provider(provider: &Provider) -> Result<Self> {
        let ec2 = checked_ec2_connection(&provider.spec.connection)?;
        Ok(Self {
            provider_namespace: provider.namespace().unwrap_or_default(),
            provider_name: provider.name_any(),
            extra_tags: ec2.tags.clone(),
            kms_key_id: ec2.kms_key_id.clone(),
        })
    }

    /// The ownership tags for the machine with `uid` in `namespace`.
    #[must_use]
    pub fn ownership(&self, uid: &str, namespace: &str) -> OwnershipTags {
        OwnershipTags::new(
            uid,
            OWNER_KIND,
            &self.provider_namespace,
            &self.provider_name,
        )
        .with_owner_namespace(namespace)
    }
}

/// Who a machine is.
#[derive(Debug, Clone, Copy)]
pub struct MachineRef<'a> {
    /// `metadata.name`: the instance's `Name` tag, for humans.
    pub name: &'a str,
    /// `metadata.uid`: the client token and the ownership tag.
    pub uid: &'a str,
    /// `metadata.namespace`: tagged, so a home-only sweep can tell its own
    /// machines' instances from a tenant namespace's.
    pub namespace: &'a str,
}

/// What one convergence pass decided.
#[derive(Clone, Debug, PartialEq)]
pub struct Pass {
    /// The status to apply.
    pub status: EC2MachineStatus,
    /// `spec.providerID` to set, once the instance ID is known.
    pub provider_id: Option<String>,
    /// When to reconcile again.
    pub requeue: Duration,
}

/// The EBS volume type of `volume_type`.
#[must_use]
pub fn volume_type(volume_type: Ec2VolumeType) -> VolumeType {
    match volume_type {
        Ec2VolumeType::Gp3 => VolumeType::Gp3,
        Ec2VolumeType::Gp2 => VolumeType::Gp2,
        Ec2VolumeType::Io1 => VolumeType::Io1,
        Ec2VolumeType::Io2 => VolumeType::Io2,
    }
}

/// The `RunInstances` request for machine `m` with `spec` under `target`:
/// one instance in `spec.zone`, its client token from the UID and the zone,
/// tagged on the instance, its root volume and its interface with the
/// ownership tags, the `Name` tag (the machine's name) and the `Provider`'s
/// extra tags.
///
///
/// An enclave machine is launched with `EnclaveOptions.Enabled` (ADR-0187
/// Decision 1) and its user data wrapped in the enclave request envelope
/// ([`launch_user_data`], ADR-0197 Decision 1); any other machine sends no
/// `EnclaveOptions` and the user's bytes unchanged.
///
/// # Errors
/// [`banlieue_aws::Error::Invalid`] when the tags break EC2's rules, the
/// request fails [`RunInstancesRequest::validate`] (user data over 16,384
/// bytes among them), or `enclaveEnabled` and `nitroEnclave` disagree.
pub fn run_request(
    target: &Target,
    m: &MachineRef<'_>,
    spec: &EC2MachineSpec,
) -> banlieue_aws::Result<RunInstancesRequest> {
    run_request_on_host(target, m, spec, None)
}

/// [`run_request`], placed on the Dedicated Host `host_id` when it is
/// `Some` (a Mac, ADR-0196 Decision 3): `Placement.HostId` names it, and the
/// client token covers the UID, the zone and the host
/// ([`client_token_for_host`]), so a second try on another host is a new
/// request rather than a mismatch.
///
/// # Errors
/// As [`run_request`]; a Mac type without a host among them.
pub fn run_request_on_host(
    target: &Target,
    m: &MachineRef<'_>,
    spec: &EC2MachineSpec,
    host_id: Option<&str>,
) -> banlieue_aws::Result<RunInstancesRequest> {
    let client_token = match host_id {
        Some(host) => client_token_for_host(m.uid, &spec.zone, host),
        None => client_token_for(m.uid, &spec.zone),
    };
    let user_data = launch_user_data(spec).map_err(banlieue_aws::Error::Invalid)?;
    let tags = target
        .ownership(m.uid, m.namespace)
        .resource_tags(Some(m.name), &target.extra_tags)?;
    let request = RunInstancesRequest {
        image_id: spec.image_id.clone(),
        instance_type: spec.instance_type.clone(),
        zone_name: spec.zone.clone(),
        subnet_id: spec.subnet_id.clone(),
        security_group_ids: spec.security_group_ids.clone(),
        root_device_name: spec.root_device_name.clone(),
        root_volume_size_gib: spec.root_volume_gi_b,
        volume_type: volume_type(spec.volume_type),
        iops: spec.iops,
        throughput: spec.throughput,
        kms_key_id: target
            .kms_key_id
            .clone()
            .or_else(|| spec.kms_key_id.clone()),
        user_data,
        client_token,
        instance_tags: tags.clone(),
        volume_tags: tags.clone(),
        network_interface_tags: tags,
        host_id: host_id.map(str::to_string),
        enclave_enabled: spec.enclave_enabled,
    };
    request.validate()?;
    Ok(request)
}

/// The power state an instance reads as: `pending` and `running` are
/// `PoweredOn`, `stopping` and `stopped` are `PoweredOff`; `None` for a
/// terminating, terminated or undocumented state.
#[must_use]
pub fn observed_power(state: &InstanceState) -> Option<PowerState> {
    match state {
        InstanceState::Pending | InstanceState::Running => Some(PowerState::PoweredOn),
        InstanceState::Stopping | InstanceState::Stopped => Some(PowerState::PoweredOff),
        InstanceState::ShuttingDown | InstanceState::Terminated | InstanceState::Other(_) => None,
    }
}

/// Whether `state` is `desired`: `PoweredOff` means **stopped**, which ends
/// compute billing.
#[must_use]
pub fn at_desired_power(desired: &PowerState, state: &InstanceState) -> bool {
    match desired {
        PowerState::PoweredOn => *state == InstanceState::Running,
        PowerState::PoweredOff => *state == InstanceState::Stopped,
        PowerState::Suspended => false,
    }
}

/// A power change: start or stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerChange {
    /// `StartInstances`.
    Start,
    /// `StopInstances`.
    Stop,
}

/// The power change that moves `state` toward `desired`, if any. An
/// instance in transition (`pending`, `stopping`) is left to finish.
#[must_use]
pub fn power_change(desired: &PowerState, state: &InstanceState) -> Option<PowerChange> {
    match (desired, state) {
        (PowerState::PoweredOn, InstanceState::Stopped) => Some(PowerChange::Start),
        (PowerState::PoweredOff, InstanceState::Running) => Some(PowerChange::Stop),
        _ => None,
    }
}

/// When to look at a booting instance again (ADR-0043 Decision 8): every
/// [`FAST_POLL`] while it was launched (or started) less than
/// [`FAST_POLL_WINDOW`] ago, or when its launch time is unknown; every
/// [`SLOW_POLL`] after.
#[must_use]
pub fn guest_poll_interval(launched: Option<jiff::Timestamp>, now: jiff::Timestamp) -> Duration {
    let Some(launched) = launched else {
        return FAST_POLL;
    };
    match Duration::try_from(now.duration_since(launched)) {
        Ok(age) if age >= FAST_POLL_WINDOW => SLOW_POLL,
        _ => FAST_POLL,
    }
}

/// The instance's addresses, as CAPI reports them: the primary private IPv4
/// (`InternalIP`) and the private DNS name (`InternalDNS`).
#[must_use]
pub fn addresses(instance: &Instance) -> Vec<MachineAddress> {
    let ip = instance.private_ip.iter().map(|address| MachineAddress {
        address_type: MachineAddressType::InternalIP,
        address: address.clone(),
    });
    let dns = instance
        .private_dns_name
        .iter()
        .map(|address| MachineAddress {
            address_type: MachineAddressType::InternalDNS,
            address: address.clone(),
        });
    ip.chain(dns).collect()
}

/// Time left before a failed create may be tried again: `Some` only while
/// `VMCreated` is `False` for a back-off reason, for this generation, and
/// younger than [`create_backoff`] of `status.createFailures`.
#[must_use]
pub fn create_backoff_remaining(
    status: &EC2MachineStatus,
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

/// The `VMCreated` reason for a create EC2 refused; `None` for a failure a
/// retry may fix soon (throttling, a 5xx, the transport, the credential),
/// which is not counted as a failed create. The classification is
/// `banlieue_aws`'s ([`CreateFailure`]).
#[must_use]
pub fn create_failure_reason(error: &AwsError) -> Option<&'static str> {
    error.create_failure().reason()
}

fn cond(
    status: &mut EC2MachineStatus,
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
    status: &mut EC2MachineStatus,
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

/// Sets `VMCreated`'s `lastTransitionTime` to `now`.
fn stamp_vm_created(status: &mut EC2MachineStatus, now: jiff::Timestamp) {
    if let Some(c) = status.conditions.iter_mut().find(|c| c.type_ == VM_CREATED) {
        c.last_transition_time = Time(now);
    }
}

/// Records a failed create on `VMCreated` and `Ready`, counting it in
/// `createFailures` (`banlieue_cloud::create_retry::record_create_failure`).
fn record_create_failure(
    status: &mut EC2MachineStatus,
    reason: &str,
    message: &str,
    generation: i64,
    now: jiff::Timestamp,
) {
    warn!(reason, message, "instance create failed");
    create_retry::record_create_failure(
        &mut status.conditions,
        &mut status.create_failures,
        reason,
        message,
        generation,
        now,
    );
}

/// The pass after an AWS error: throttling and transient failures wait and
/// come back. The status keeps everything known.
fn aws_error(
    mut status: EC2MachineStatus,
    error: &AwsError,
    provider_id: Option<String>,
    generation: i64,
) -> Pass {
    if error.is_throttled() {
        not_ready(
            &mut status,
            reasons::THROTTLED,
            format!(
                "EC2 throttled the call; retrying in {}s",
                THROTTLED_REQUEUE.as_secs()
            ),
            generation,
        );
        return Pass {
            status,
            provider_id,
            requeue: THROTTLED_REQUEUE,
        };
    }
    warn!(error = %error, "EC2 call failed");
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

/// The pass after a failure outside EC2 (the API server): reported, and
/// tried again after [`AWS_ERROR_REQUEUE`].
fn failed(
    mut status: EC2MachineStatus,
    message: &str,
    provider_id: Option<String>,
    generation: i64,
) -> Pass {
    warn!(error = message, "machine pass failed");
    not_ready(&mut status, reasons::AWS_ERROR, message, generation);
    Pass {
        status,
        provider_id,
        requeue: AWS_ERROR_REQUEUE,
    }
}

/// The `providerID` of the stored instance in `spec.zone`, if one is stored.
fn stored_provider_id(status: &EC2MachineStatus, spec: &EC2MachineSpec) -> Option<String> {
    status
        .instance_id
        .as_deref()
        .map(|id| ec2_provider_id(&spec.zone, id))
}

/// The instance a previous pass created for `uid`, found by its ownership
/// tag: one not terminating, preferably in `zone`.
///
/// # Errors
/// The tag search's EC2 error.
async fn adoptable(
    api: &dyn Ec2Api,
    uid: &str,
    zone: &str,
) -> banlieue_aws::Result<Option<Instance>> {
    let found = api.find_instances_by_tag(TAG_OWNER_UID, uid).await?;
    let alive: Vec<&Instance> = owned_instances(&found, uid)
        .into_iter()
        .filter(|i| !i.state.is_gone())
        .collect();
    if alive.len() > 1 {
        warn!(
            count = alive.len(),
            "more than one live instance is tagged with this machine; adopting one, the finalizer terminates all"
        );
    }
    let chosen = alive
        .iter()
        .find(|i| i.zone_name == zone)
        .or_else(|| alive.first())
        .map(|i| (*i).clone());
    Ok(chosen)
}

/// Brings EC2 in line with `spec` and reports what was observed.
///
/// Never fails: an EC2 error becomes a condition and a requeue interval, so
/// the status always says why the machine is where it is. A Mac machine
/// needs [`converge_with_hosts`]; here it is refused before any launch.
pub async fn converge(
    api: &dyn Ec2Api,
    target: &Target,
    m: &MachineRef<'_>,
    spec: &EC2MachineSpec,
    prior: Option<&EC2MachineStatus>,
    generation: i64,
    now: jiff::Timestamp,
) -> Pass {
    converge_with_hosts(api, target, m, spec, prior, None, generation, now).await
}

/// [`converge`], with what a Mac machine needs to get a Dedicated Host
/// (ADR-0196 Decisions 3 and 6). `hosts` is ignored for any other type.
#[allow(clippy::too_many_arguments)]
pub async fn converge_with_hosts(
    api: &dyn Ec2Api,
    target: &Target,
    m: &MachineRef<'_>,
    spec: &EC2MachineSpec,
    prior: Option<&EC2MachineStatus>,
    hosts: Option<&HostAccess<'_>>,
    generation: i64,
    now: jiff::Timestamp,
) -> Pass {
    let mut status = prior.cloned().unwrap_or_default();
    status.failure_domain.clone_from(&spec.failure_domain);

    if let Err(why) = spec.validate() {
        not_ready(&mut status, reasons::INVALID_SPEC, why, generation);
        status.observed_generation = Some(generation);
        return Pass {
            status,
            provider_id: None,
            requeue: STEADY_REQUEUE,
        };
    }
    // Status is user-editable: an ID that is not one is not sent to EC2.
    if let Some(bad) = status
        .instance_id
        .as_deref()
        .filter(|id| !is_instance_id(id))
    {
        warn!(
            instance_id = bad,
            "dropping a stored instance ID that is not one"
        );
        status.instance_id = None;
    }

    let instance = match status.instance_id.clone() {
        Some(id) => match api.describe_instance(&id).await {
            Ok(Some(instance)) => instance,
            Ok(None) => return unseen(status, spec, &id, generation),
            Err(e) => {
                let provider_id = stored_provider_id(&status, spec);
                return aws_error(status, &e, provider_id, generation);
            }
        },
        None => match adoptable(api, m.uid, &spec.zone).await {
            Ok(Some(instance)) if instance.enclave_enabled != spec.enclave_enabled => {
                return enclave_mismatch(status, spec, &instance, generation, now);
            }
            Ok(Some(instance)) => {
                info!(instance_id = %instance.instance_id, "{LOG_ADOPTING}");
                status.instance_id = Some(instance.instance_id.clone());
                instance
            }
            Ok(None) => {
                return create(api, target, m, spec, status, hosts, generation, now).await;
            }
            Err(e) => return aws_error(status, &e, None, generation),
        },
    };

    // Adopt only what is tagged as ours: an ID alone is not ownership.
    if !owned_by(&instance.tags, m.uid) {
        let owner = describe_owner(instance.tags.get(TAG_OWNER_UID).map(String::as_str));
        let message = format!(
            "instance {} {owner}; it is not this machine's and is left alone",
            instance.instance_id
        );
        warn!(instance_id = %instance.instance_id, "the stored instance is not tagged as ours");
        status.instance_id = None;
        status.instance_state = None;
        status.addresses.clear();
        record_create_failure(
            &mut status,
            reasons::FOREIGN_RESOURCE,
            &message,
            generation,
            now,
        );
        let requeue = create_backoff(status.create_failures);
        return Pass {
            status,
            provider_id: None,
            requeue,
        };
    }

    cond(
        &mut status,
        VM_CREATED,
        condition_status::TRUE,
        reasons::INSTANCE_EXISTS,
        format!("instance {} exists", instance.instance_id),
        generation,
    );
    status.create_failures = 0;
    observe(api, m, spec, instance, status, hosts, generation, now).await
}

/// Words for an instance's Nitro Enclaves option.
fn enclave_word(enabled: bool) -> &'static str {
    if enabled { "on" } else { "off" }
}

/// An instance tagged as this machine's whose Nitro Enclaves option is not
/// the spec's is never adopted (ADR-0187 Decision 1: EC2 cannot change the
/// option on an existing instance). Reported as a failed create, under the
/// same back-off; the finalizer still terminates it, since it carries this
/// machine's tag.
fn enclave_mismatch(
    mut status: EC2MachineStatus,
    spec: &EC2MachineSpec,
    instance: &Instance,
    generation: i64,
    now: jiff::Timestamp,
) -> Pass {
    status.observed_generation = Some(generation);
    if let Some(wait) = create_backoff_remaining(&status, generation, now) {
        return Pass {
            status,
            provider_id: None,
            requeue: wait,
        };
    }
    let message = format!(
        "instance {} is tagged as this machine's but has Nitro Enclaves {}, and the spec asks for them {}; it is not adopted, and is terminated when this machine is deleted",
        instance.instance_id,
        enclave_word(instance.enclave_enabled),
        enclave_word(spec.enclave_enabled)
    );
    warn!(instance_id = %instance.instance_id, "the tagged instance's enclave option differs from the spec; not adopting it");
    record_create_failure(
        &mut status,
        reasons::ENCLAVE_MISMATCH,
        &message,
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

/// The stored instance describes as not found: not visible yet when it was
/// never seen, gone when it was.
fn unseen(mut status: EC2MachineStatus, spec: &EC2MachineSpec, id: &str, generation: i64) -> Pass {
    let provider_id = Some(ec2_provider_id(&spec.zone, id));
    status.observed_generation = Some(generation);
    if status.instance_state.is_none() {
        not_ready(
            &mut status,
            reasons::CREATING,
            format!("instance {id} was created; EC2 does not show it yet"),
            generation,
        );
        return Pass {
            status,
            provider_id,
            requeue: FAST_POLL,
        };
    }
    instance_terminated(&mut status, id, generation);
    Pass {
        status,
        provider_id,
        requeue: STEADY_REQUEUE,
    }
}

/// Reports an instance that ended outside banlieue.
fn instance_terminated(status: &mut EC2MachineStatus, id: &str, generation: i64) {
    warn!(
        instance_id = id,
        "the instance was terminated outside banlieue"
    );
    status.instance_state = Some(InstanceState::Terminated.as_str().to_string());
    status.addresses.clear();
    status.observed_power_state = None;
    // A Mac's host is scrubbed once its instance is gone: a hostID kept here
    // would hold it, unreleased and billing, until the machine is deleted.
    mac_machine::park(status);
    not_ready(
        status,
        reasons::INSTANCE_TERMINATED,
        format!(
            "instance {id} was terminated outside banlieue; it is not replaced, delete this machine to recover"
        ),
        generation,
    );
}

/// Launches the instance. Called only when none is stored or tagged. A Mac
/// gets its host first ([`mac_machine::host_for`]), which may take passes.
#[allow(clippy::too_many_arguments)]
async fn create(
    api: &dyn Ec2Api,
    target: &Target,
    m: &MachineRef<'_>,
    spec: &EC2MachineSpec,
    mut status: EC2MachineStatus,
    hosts: Option<&HostAccess<'_>>,
    generation: i64,
    now: jiff::Timestamp,
) -> Pass {
    status.observed_generation = Some(generation);
    if let Some(wait) = create_backoff_remaining(&status, generation, now) {
        return Pass {
            status,
            provider_id: None,
            requeue: wait,
        };
    }
    let host_id = if mac_machine::is_mac(spec) {
        match mac_machine::host_for(api, hosts, m.uid, spec, &mut status, generation, now).await {
            HostGate::Use(host_id) => Some(host_id),
            HostGate::Wait { requeue, waiting } => {
                if let Some(message) = waiting {
                    not_ready(
                        &mut status,
                        host_conditions::REASON_AWAITING,
                        message,
                        generation,
                    );
                }
                return Pass {
                    status,
                    provider_id: None,
                    requeue,
                };
            }
            HostGate::Refused { reason, message } => {
                record_create_failure(&mut status, reason, &message, generation, now);
                let requeue = create_backoff(status.create_failures);
                return Pass {
                    status,
                    provider_id: None,
                    requeue,
                };
            }
            HostGate::Aws(e) => return aws_error(status, &e, None, generation),
            HostGate::Failed(message) => return failed(status, &message, None, generation),
        }
    } else {
        None
    };
    let request = match run_request_on_host(target, m, spec, host_id.as_deref()) {
        Ok(request) => request,
        Err(e) => {
            record_create_failure(
                &mut status,
                reasons::CREATE_REFUSED,
                &e.status_message(),
                generation,
                now,
            );
            let requeue = create_backoff(status.create_failures);
            return Pass {
                status,
                provider_id: None,
                requeue,
            };
        }
    };
    info!(zone = %spec.zone, instance_type = %spec.instance_type, "launching instance");
    match api.run_instance(&request).await {
        Ok(id) => {
            info!(instance_id = %id, "RunInstances returned the instance; observing it on the next pass");
            status.instance_id = Some(id.clone());
            status.instance_state = None;
            status.create_failures = 0;
            cond(
                &mut status,
                VM_CREATED,
                condition_status::TRUE,
                reasons::INSTANCE_EXISTS,
                format!("instance {id} created"),
                generation,
            );
            // The create time: the finalizer waits this long for a fresh ID
            // to become visible before calling it gone.
            stamp_vm_created(&mut status, now);
            not_ready(
                &mut status,
                reasons::CREATING,
                format!("instance {id} created; waiting for it to run"),
                generation,
            );
            Pass {
                status,
                provider_id: Some(ec2_provider_id(&spec.zone, &id)),
                requeue: FAST_POLL,
            }
        }
        Err(e) if e.is_host_unavailable() && host_id.is_some() => {
            let (requeue, message) = mac_machine::after_refusal(
                api,
                hosts,
                spec,
                &mut status,
                None,
                &e,
                generation,
                now,
            )
            .await;
            not_ready(
                &mut status,
                host_conditions::REASON_AWAITING,
                message,
                generation,
            );
            Pass {
                status,
                provider_id: None,
                requeue,
            }
        }
        Err(e) => match create_failure_reason(&e) {
            Some(reason) => {
                record_create_failure(&mut status, reason, &e.status_message(), generation, now);
                let requeue = create_backoff(status.create_failures);
                Pass {
                    status,
                    provider_id: None,
                    requeue,
                }
            }
            None => aws_error(status, &e, None, generation),
        },
    }
}

/// The zone ID of zone `name` in this account, `None` when it cannot be
/// read this pass (retried on the next).
async fn zone_id(api: &dyn Ec2Api, name: &str) -> Option<String> {
    match api.availability_zones().await {
        Ok(zones) => zones
            .into_iter()
            .find(|z| z.name == name)
            .map(|z| z.id)
            .filter(|id| !id.is_empty()),
        Err(e) => {
            debug!(error = %e, "zone IDs not readable this pass");
            None
        }
    }
}

/// The NitroTPM's EK public keys, RSA-2048 then ECC P-384, as PEM
/// `SubjectPublicKeyInfo` (ADR-0167 Decision 1).
///
/// # Errors
/// The first read's EC2 error; not found means "not yet".
async fn endorsement_keys(api: &dyn Ec2Api, id: &str) -> banlieue_aws::Result<Vec<String>> {
    let mut keys = Vec::new();
    for key_type in [EkKeyType::Rsa2048, EkKeyType::EccSecP384] {
        let ek = api.tpm_ek_pub(id, key_type).await?;
        keys.push(to_pem_spki(&ek.key_value));
    }
    Ok(keys)
}

/// When to look at the instance again while it boots: a Mac on its own
/// cadence ([`mac_machine::mac_poll_interval`]), any other type on
/// [`guest_poll_interval`].
#[must_use]
pub fn poll_interval(
    spec: &EC2MachineSpec,
    launched: Option<jiff::Timestamp>,
    now: jiff::Timestamp,
) -> Duration {
    if mac_machine::is_mac(spec) {
        return mac_machine::mac_poll_interval(launched, now);
    }
    guest_poll_interval(launched, now)
}

/// What starting a stopped Mac came to.
enum MacStart {
    /// `StartInstances` answered with this state.
    Started(InstanceState),
    /// Not started this pass: come back after `requeue`; `Ready=False`,
    /// reason `AwaitingHost`, with `message`.
    Wait { requeue: Duration, message: String },
    /// An AWS failure that may pass.
    Aws(AwsError),
    /// Any other failure.
    Failed(String),
}

/// Whether `error` says the host named cannot take the instance now, or is
/// gone. [`mac_machine::after_refusal`] then decides whether to keep it.
fn host_refused(error: &AwsError) -> bool {
    error.is_host_unavailable() || error.is_not_found()
}

/// Starts a stopped Mac (ADR-0196 Decision 6): a host in its own zone first
/// ([`mac_machine::host_for`]), then `ModifyInstancePlacement` onto it when
/// the instance names another, then `StartInstances`. A machine that cannot
/// have a host waits; it is never re-created elsewhere, which would lose its
/// disk.
#[allow(clippy::too_many_arguments)]
async fn start_mac(
    api: &dyn Ec2Api,
    m: &MachineRef<'_>,
    spec: &EC2MachineSpec,
    instance: &Instance,
    status: &mut EC2MachineStatus,
    hosts: Option<&HostAccess<'_>>,
    generation: i64,
    now: jiff::Timestamp,
) -> MacStart {
    let id = instance.instance_id.as_str();
    let host_id = match mac_machine::host_for(api, hosts, m.uid, spec, status, generation, now)
        .await
    {
        HostGate::Use(host_id) => host_id,
        HostGate::Wait { requeue, waiting } => {
            return MacStart::Wait {
                requeue,
                message: waiting.unwrap_or_else(|| {
                    format!("instance {id} is stopped; finding a Dedicated Host to start it on")
                }),
            };
        }
        HostGate::Refused { message, .. } => {
            return MacStart::Wait {
                requeue: mac_machine::HOST_WAIT_REQUEUE,
                message: format!(
                    "instance {id} is stopped and no Dedicated Host can be had in {}: {message}; it waits there, since its disk cannot leave the zone",
                    spec.zone
                ),
            };
        }
        HostGate::Aws(e) => return MacStart::Aws(e),
        HostGate::Failed(message) => return MacStart::Failed(message),
    };
    let moved = if instance.host_id.as_deref() == Some(host_id.as_str()) {
        Ok(())
    } else {
        api.set_instance_host(id, &host_id).await.inspect(|()| {
            info!(instance_id = id, host = %host_id, "pointed the stopped Mac at its new host");
        })
    };
    let started = match moved {
        Ok(()) => api.start_instance(id).await,
        Err(e) => Err(e),
    };
    match started {
        Ok(after) => MacStart::Started(after),
        Err(e) if host_refused(&e) => {
            let (requeue, message) =
                mac_machine::after_refusal(api, hosts, spec, status, Some(id), &e, generation, now)
                    .await;
            MacStart::Wait { requeue, message }
        }
        Err(e) => MacStart::Aws(e),
    }
}

/// Folds an owned instance's state, address, guest and power into status,
/// changing power state when it differs from `spec`.
#[allow(clippy::too_many_arguments)]
async fn observe(
    api: &dyn Ec2Api,
    m: &MachineRef<'_>,
    spec: &EC2MachineSpec,
    instance: Instance,
    mut status: EC2MachineStatus,
    hosts: Option<&HostAccess<'_>>,
    generation: i64,
    now: jiff::Timestamp,
) -> Pass {
    let mac = mac_machine::is_mac(spec);
    let id = instance.instance_id.clone();
    let zone = if instance.zone_name.is_empty() {
        spec.zone.clone()
    } else {
        instance.zone_name.clone()
    };
    let provider_id = Some(ec2_provider_id(&zone, &id));
    status.observed_generation = Some(generation);

    if instance.state.is_gone() {
        instance_terminated(&mut status, &id, generation);
        return Pass {
            status,
            provider_id,
            requeue: STEADY_REQUEUE,
        };
    }

    status.instance_state = Some(instance.state.as_str().to_string());
    status.enclave_enabled = instance.enclave_enabled;
    status.addresses = addresses(&instance);
    status.observed_power_state = observed_power(&instance.state);
    if status.zone_id.is_none() {
        status.zone_id = zone_id(api, &zone).await;
    }
    // Non-negotiable 6: provisioned once EC2 shows it running; a stop later
    // does not un-provision it.
    let provisioned =
        status.initialization.provisioned == Some(true) || instance.state == InstanceState::Running;
    status.initialization.provisioned = Some(provisioned);
    // A Mac on a host names it in status: an adopted instance, or one whose
    // status write was lost, so the host is never read as free.
    if mac
        && matches!(
            instance.state,
            InstanceState::Pending | InstanceState::Running
        )
        && let Some(host_id) = instance.host_id.as_deref()
    {
        mac_machine::record_running_host(&mut status, host_id, generation);
    }

    let running = instance.state == InstanceState::Running;
    let mut poll_soon = !running && instance.state != InstanceState::Stopped;

    // One console read per pass serves both: GuestReady (ADR-0175), sticky
    // once seen, and for an enclave machine EnclaveRunning, read on every
    // pass including after GuestReady (ADR-0197 Decision 3). The enclave
    // asks for no shorter requeue of its own.
    let enclave = spec.enclave_enabled;
    if running && mac {
        // A Mac has no serial console output (ADR-0196 Decision 7).
        if !status.guest_installed {
            poll_soon |= read_mac_guest(api, &id, &mut status, generation).await;
        }
    } else if running && (!status.guest_installed || enclave) {
        let console = api.console_output(&id).await;
        if !status.guest_installed {
            poll_soon |= read_guest(&console, &id, &mut status, generation);
        }
        if enclave {
            read_enclave(&console, &id, &mut status, generation);
        }
    }
    if status.guest_installed {
        let (reason, message) = if mac {
            (
                reasons::INSTANCE_REACHABLE,
                "EC2's instance status check passed; a Mac has no console to report on, so this does not show that its user data ran",
            )
        } else {
            (
                reasons::GUEST_REPORTED_READY,
                "the guest reported ready on the serial console",
            )
        };
        cond(
            &mut status,
            condition_types::GUEST_READY,
            condition_status::TRUE,
            reason,
            message,
            generation,
        );
    }

    // IMDS off once the guest is ready (ADR-0174 Decision 3), once. Never on
    // a Mac (ADR-0196 Decision 7): its status check can pass before user data
    // is read, and `ec2-macos-init` waits for IMDS on every boot, before it
    // hardens SSH and sets up the network.
    if status.guest_installed && !status.imds_disabled && !mac {
        match api.disable_instance_metadata(&id).await {
            Ok(()) => {
                info!(instance_id = %id, "turned the instance metadata endpoint off");
                status.imds_disabled = true;
            }
            Err(e) => {
                warn!(instance_id = %id, error = %e, "IMDS not turned off this pass");
                poll_soon = true;
            }
        }
    }

    // The NitroTPM's EK public keys, host-side (ADR-0167).
    if spec.tpm_enabled && running && status.tpm_endorsement_public_keys.is_empty() {
        match endorsement_keys(api, &id).await {
            Ok(keys) => {
                info!(instance_id = %id, "read the NitroTPM endorsement public keys");
                status.tpm_endorsement_public_keys = keys;
            }
            Err(e) if e.is_not_found() || e.is_throttled() => {
                debug!(instance_id = %id, error = %e, "EK public key not readable yet");
                poll_soon = true;
            }
            Err(e) => warn!(instance_id = %id, error = %e, "EK public key read failed"),
        }
    }

    // Power: stop or start, never waiting for the change.
    let mut state = instance.state.clone();
    if let Some(change) = power_change(&spec.desired_power_state, &state) {
        info!(instance_id = %id, ?change, "changing power state");
        let changed = match change {
            PowerChange::Start if mac => {
                match start_mac(api, m, spec, &instance, &mut status, hosts, generation, now).await
                {
                    MacStart::Started(after) => Ok(after),
                    MacStart::Wait { requeue, message } => {
                        not_ready(
                            &mut status,
                            host_conditions::REASON_AWAITING,
                            message,
                            generation,
                        );
                        return Pass {
                            status,
                            provider_id,
                            requeue,
                        };
                    }
                    MacStart::Aws(e) => Err(e),
                    MacStart::Failed(message) => {
                        return failed(status, &message, provider_id, generation);
                    }
                }
            }
            PowerChange::Start => api.start_instance(&id).await,
            PowerChange::Stop => api.stop_instance(&id).await,
        };
        match changed {
            Ok(after) => state = after,
            Err(e) => return aws_error(status, &e, provider_id, generation),
        }
        status.instance_state = Some(state.as_str().to_string());
        status.observed_power_state = observed_power(&state);
        poll_soon = true;
    }
    // A parked Mac holds no host (ADR-0196 Decision 6): once it is stopped,
    // its host is scrubbed and the Provider pass may release it.
    if mac && state == InstanceState::Stopped && spec.desired_power_state == PowerState::PoweredOff
    {
        mac_machine::park(&mut status);
    }
    if state != InstanceState::Running {
        // A parent that is not running runs no enclave, including one this
        // pass just stopped: drop the last report rather than keep saying
        // True. Absent, never False, so a pool does not reap a member for
        // being powered off.
        status
            .conditions
            .retain(|c| c.type_ != condition_types::ENCLAVE_RUNNING);
    }

    if !provisioned {
        not_ready(
            &mut status,
            reasons::INSTANCE_PENDING,
            format!("instance {id} is {}", state.as_str()),
            generation,
        );
        return Pass {
            status,
            provider_id,
            requeue: poll_interval(spec, instance.launch_time, now),
        };
    }
    if !at_desired_power(&spec.desired_power_state, &state) {
        not_ready(
            &mut status,
            reasons::AWAITING_POWER_STATE,
            format!(
                "instance {id} is {}; want {:?}",
                state.as_str(),
                spec.desired_power_state
            ),
            generation,
        );
        return Pass {
            status,
            provider_id,
            requeue: poll_interval(spec, instance.launch_time, now),
        };
    }
    cond(
        &mut status,
        condition_types::READY,
        condition_status::TRUE,
        reasons::INSTANCE_READY,
        "instance provisioned and at its desired power state",
        generation,
    );
    let requeue = if poll_soon {
        poll_interval(spec, instance.launch_time, now)
    } else {
        STEADY_REQUEUE
    };
    Pass {
        status,
        provider_id,
        requeue,
    }
}

/// Reads this pass's `console` for the latest enclave line naming this
/// instance and sets `EnclaveRunning` from it (ADR-0197 Decision 3). No
/// line, or a console not readable this pass, leaves the condition as it
/// was: absent until the guest first reports, so a booting member is never
/// taken for a stopped one.
fn read_enclave(
    console: &banlieue_aws::Result<String>,
    id: &str,
    status: &mut EC2MachineStatus,
    generation: i64,
) {
    let text = match console {
        Ok(text) => text,
        Err(e) => {
            debug!(instance_id = id, error = %e, "console not readable this pass; EnclaveRunning unchanged");
            return;
        }
    };
    let boot_note = |boot: &Option<String>| {
        boot.as_deref()
            .map(|b| format!(" (boot {b})"))
            .unwrap_or_default()
    };
    match latest_enclave_report(text, id) {
        None => {}
        Some(EnclaveReport::Running { boot }) => cond(
            status,
            condition_types::ENCLAVE_RUNNING,
            condition_status::TRUE,
            reasons::ENCLAVE_RUNNING,
            format!(
                "the guest reports its Nitro Enclave running{}",
                boot_note(&boot)
            ),
            generation,
        ),
        Some(EnclaveReport::Stopped { boot, reason }) => {
            warn!(instance_id = id, reason = %reason, "the guest reports its Nitro Enclave stopped");
            cond(
                status,
                condition_types::ENCLAVE_RUNNING,
                condition_status::FALSE,
                reasons::ENCLAVE_STOPPED,
                format!(
                    "the guest reports its Nitro Enclave stopped: {reason}{}; banlieue does not restart it",
                    boot_note(&boot)
                ),
                generation,
            );
        }
    }
}

/// Reads a Mac's instance status check, setting `guestInstalled` once it
/// passes and `GuestReady=False` until then. Returns whether to look again
/// soon.
async fn read_mac_guest(
    api: &dyn Ec2Api,
    id: &str,
    status: &mut EC2MachineStatus,
    generation: i64,
) -> bool {
    let message = match api.instance_reachable(id).await {
        Ok(true) => {
            info!(instance_id = id, "the Mac passed its instance status check");
            status.guest_installed = true;
            return false;
        }
        Ok(false) => "the instance status check has not passed yet".to_string(),
        Err(e) => {
            warn!(instance_id = id, error = %e, "instance status not readable this pass");
            format!(
                "the instance status check could not be read: {}",
                e.status_message()
            )
        }
    };
    cond(
        status,
        condition_types::GUEST_READY,
        condition_status::FALSE,
        reasons::AWAITING_GUEST,
        message,
        generation,
    );
    true
}

/// Reads this pass's `console` for this instance's ready line, setting
/// `guestInstalled` and `GuestReady`. Returns whether to look again soon.
fn read_guest(
    console: &banlieue_aws::Result<String>,
    id: &str,
    status: &mut EC2MachineStatus,
    generation: i64,
) -> bool {
    let text = match console {
        Ok(text) => text,
        Err(e) => {
            debug!(instance_id = id, error = %e, "console not readable this pass");
            cond(
                status,
                condition_types::GUEST_READY,
                condition_status::FALSE,
                reasons::AWAITING_GUEST,
                "the serial console could not be read this pass",
                generation,
            );
            return true;
        }
    };
    match ready_state(text, id) {
        ReadyState::Ready => {
            info!(instance_id = id, "the guest reported ready");
            status.guest_installed = true;
            false
        }
        ReadyState::NotYet => {
            cond(
                status,
                condition_types::GUEST_READY,
                condition_status::FALSE,
                reasons::AWAITING_GUEST,
                "no ready line on the serial console yet",
                generation,
            );
            true
        }
        ReadyState::OtherInstance(other) => {
            warn!(instance_id = id, other = %other, "a ready line names another instance; not taken");
            cond(
                status,
                condition_types::GUEST_READY,
                condition_status::FALSE,
                reasons::READY_LINE_MISMATCH,
                format!("the console's ready line names instance {other}, not {id}"),
                generation,
            );
            true
        }
    }
}

/// Where a deletion stands.
#[derive(Clone, Debug, PartialEq)]
pub enum Finalized {
    /// Every instance this machine owned is terminated and no volume tagged
    /// as its remains: remove the finalizer.
    Done,
    /// Waiting on EC2; apply the status and come back after the interval.
    Waiting(Box<EC2MachineStatus>, Duration),
}

/// Whether a create stamped on `VMCreated` is recent enough that an unseen
/// instance is still "not visible yet".
fn within_visibility_grace(status: &EC2MachineStatus, now: jiff::Timestamp) -> bool {
    find_condition(&status.conditions, VM_CREATED)
        .filter(|c| c.status == condition_status::TRUE)
        .and_then(|c| Duration::try_from(now.duration_since(c.last_transition_time.0)).ok())
        .is_some_and(|age| age < VISIBILITY_GRACE)
}

/// Terminates `instance` unless it already is; returns whether it is still
/// on its way out.
///
/// # Errors
/// EC2's error for the terminate.
async fn terminate(api: &dyn Ec2Api, instance: &Instance) -> banlieue_aws::Result<bool> {
    match instance.state {
        InstanceState::Terminated => return Ok(false),
        InstanceState::ShuttingDown => return Ok(true),
        _ => {}
    }
    info!(instance_id = %instance.instance_id, "terminating instance");
    let after = api.terminate_instance(&instance.instance_id).await?;
    Ok(after.is_some_and(|state| state != InstanceState::Terminated))
}

/// Whether `volume` carries every ownership tag naming this machine: its
/// UID, the `EC2Machine` kind and `target`'s `Provider`. Anything less is
/// never touched.
#[must_use]
pub fn volume_is_ours(volume: &Volume, target: &Target, m: &MachineRef<'_>) -> bool {
    let expected = target.ownership(m.uid, m.namespace);
    owned_by(&volume.tags, m.uid)
        && volume.tags.get(TAG_OWNER_KIND) == Some(&expected.owner_kind)
        && volume.tags.get(TAG_PROVIDER) == Some(&expected.provider)
}

/// The leftover-volume check, once every instance is terminated or gone:
/// deletes each of this machine's volumes that is `available` (or `error`)
/// and returns whether any is still there (`in-use`, `creating`,
/// `deleting`, or just deleted). A volume `deleted`, no longer listed, or
/// not found when deleted is gone.
///
/// # Errors
/// EC2's error for the describe or a delete, not-found excepted.
async fn sweep_volumes(
    api: &dyn Ec2Api,
    target: &Target,
    m: &MachineRef<'_>,
) -> banlieue_aws::Result<bool> {
    let mut waiting = false;
    for volume in api.find_volumes_by_tag(TAG_OWNER_UID, m.uid).await? {
        if !volume_is_ours(&volume, target, m) {
            warn!(
                volume_id = %volume.volume_id,
                "NOT deleting a volume tagged with this machine's UID: its other ownership tags do not name this machine"
            );
            continue;
        }
        if volume.state == VolumeState::Deleted {
            continue;
        }
        if !volume.state.is_deletable() {
            debug!(volume_id = %volume.volume_id, state = volume.state.as_str(), "waiting for a volume to detach or finish deleting");
            waiting = true;
            continue;
        }
        info!(volume_id = %volume.volume_id, state = volume.state.as_str(), "deleting a leftover volume");
        match api.delete_volume(&volume.volume_id).await {
            Ok(()) => waiting = true,
            Err(e) if e.is_not_found() => {}
            Err(e) => return Err(e),
        }
    }
    Ok(waiting)
}

/// Terminates every instance tagged with this machine's UID (the stored one
/// and any a lost create response left), and once each is terminated or
/// gone, deletes the volumes left tagged as this machine's (ADR-0158
/// Decision 6, ADR-0174 Decision 3). Finishes when neither remains. Already
/// gone is success. Nothing untagged is ever terminated or deleted: a
/// stored ID whose instance is not tagged as ours is left alone, with a
/// warning, and so is a volume whose ownership tags do not all name this
/// machine and `target`'s `Provider`.
///
/// # Errors
/// An EC2 error other than throttling (which waits); the finalizer must stay
/// until the instances and volumes are really gone.
pub async fn finalize(
    api: &dyn Ec2Api,
    target: &Target,
    m: &MachineRef<'_>,
    prior: Option<&EC2MachineStatus>,
    now: jiff::Timestamp,
) -> banlieue_aws::Result<Finalized> {
    match finalize_pass(api, target, m, prior, now).await {
        Err(e) if e.is_throttled() => Ok(Finalized::Waiting(
            Box::new(prior.cloned().unwrap_or_default()),
            THROTTLED_REQUEUE,
        )),
        other => other,
    }
}

async fn finalize_pass(
    api: &dyn Ec2Api,
    target: &Target,
    m: &MachineRef<'_>,
    prior: Option<&EC2MachineStatus>,
    now: jiff::Timestamp,
) -> banlieue_aws::Result<Finalized> {
    let mut status = prior.cloned().unwrap_or_default();
    let mut waiting = false;
    // The stored instance, once described (owned or not): the tag search
    // below leaves it alone then. One not visible yet is left to that search.
    let mut handled: Option<String> = None;
    let stored = status.instance_id.clone().filter(|id| is_instance_id(id));

    if let Some(id) = &stored {
        match api.describe_instance(id).await? {
            Some(instance) if owned_by(&instance.tags, m.uid) => {
                waiting |= terminate(api, &instance).await?;
                status.instance_state = Some(instance.state.as_str().to_string());
                handled = Some(id.clone());
            }
            Some(_) => {
                handled = Some(id.clone());
                warn!(
                instance_id = %id,
                    "NOT terminating the stored instance: it is not tagged as this machine's"
                );
            }
            None if status.instance_state.is_none() && within_visibility_grace(&status, now) => {
                debug!(instance_id = %id, "the created instance is not visible yet; waiting to terminate it");
                waiting = true;
            }
            None => debug!(instance_id = %id, "the stored instance is gone"),
        }
    }

    // A create whose response was lost leaves an instance only the tag
    // names (a create in flight is caught here on a later pass).
    let tagged = api.find_instances_by_tag(TAG_OWNER_UID, m.uid).await?;
    for instance in owned_instances(&tagged, m.uid)
        .into_iter()
        .filter(|i| handled.as_deref() != Some(i.instance_id.as_str()))
    {
        waiting |= terminate(api, instance).await?;
    }

    if waiting {
        return Ok(Finalized::Waiting(Box::new(status), DELETE_POLL));
    }
    // Only once every instance is gone: an attached volume cannot be
    // deleted, and the root volume normally goes with its instance.
    if sweep_volumes(api, target, m).await? {
        return Ok(Finalized::Waiting(Box::new(status), DELETE_POLL));
    }
    Ok(Finalized::Done)
}

/// Reconcile one `EC2Machine`.
///
/// # Errors
/// [`Error`] on Kubernetes API failure, a missing or invalid `Provider`, or
/// an EC2 failure during deletion.
pub async fn reconcile(machine: Arc<EC2Machine>, ctx: Arc<Context>) -> Result<Action> {
    let namespace = machine
        .namespace()
        .ok_or(Error::Missing("EC2Machine.metadata.namespace"))?;
    let name = machine.name_any();
    let uid = machine
        .uid()
        .ok_or(Error::Missing("EC2Machine.metadata.uid"))?;
    let generation = machine.metadata.generation.unwrap_or(0);
    let deleting = machine.metadata.deletion_timestamp.is_some();
    let span = tracing::info_span!("reconcile", kind = "EC2Machine", %namespace, %name, generation);
    let _enter = span.enter();

    // A namespace the selector does not pick is not ours (ADR-0133); a
    // deleting machine is never skipped, or its instance would be stranded.
    if let Some(action) = ctx.skip_unserved(&namespace, deleting) {
        return Ok(action);
    }
    // Another Provider's machine is its own workload's (bug-178).
    if !ctx.serves_machine(&namespace, &machine.spec.provider_ref) {
        return Ok(Action::await_change());
    }

    // The Provider is read from this provider's HOME namespace, never the
    // machine's (ADR-0133 Decision 5).
    let home = ctx.home_namespace(&namespace);
    let api: Api<EC2Machine> = Api::namespaced(ctx.client.clone(), &namespace);
    let providers: Api<Provider> = Api::namespaced(ctx.client.clone(), home);
    let provider = providers.get(&machine.spec.provider_ref.name).await?;
    let target = Target::from_provider(&provider)?;
    let ec2 = ctx.ec2.build(&provider).await?;
    let m = MachineRef {
        name: &name,
        uid: &uid,
        namespace: &namespace,
    };

    if deleting {
        info!("finalizing EC2Machine");
        return match finalize(
            ec2.as_ref(),
            &target,
            &m,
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
    // Before any create: an instance must never exist without the finalizer
    // that terminates it.
    ensure_finalizer(&api, machine.as_ref(), MACHINE_FINALIZER).await?;

    // A Mac gets its Dedicated Host under the Provider's lock (ADR-0196
    // Decision 3), knowing every host the live machines name.
    let finalizer = ProviderFinalizer::new(ctx.client.clone(), home, &provider.name_any());
    let access = if mac_machine::is_mac(&machine.spec) {
        Some(HostAccess {
            locks: &ctx.host_locks,
            provider: &provider,
            finalizer: &finalizer,
            assigned: assigned_host_ids(&ctx, home).await?,
        })
    } else {
        None
    };
    let pass = converge_with_hosts(
        ec2.as_ref(),
        &target,
        &m,
        &machine.spec,
        machine.status.as_ref(),
        access.as_ref(),
        generation,
        jiff::Timestamp::now(),
    )
    .await;
    // The status first: it holds the instance ID, the one record of a create
    // EC2 accepted. The client token makes a lost one harmless anyway.
    patch_status(&api, &name, &pass.status).await?;
    if let Some(id) = pass.provider_id.as_deref()
        && machine.spec.provider_id.as_deref() != Some(id)
    {
        apply_provider_id(&api, &name, FIELD_MANAGER_PROVIDER_EC2, id).await?;
    }
    // ADR-0178 Decision 2 (wired for EC2 by ADR-0158 Decision 7): a zone
    // that refused this instance type is news for every placement of the
    // type, recorded before the controller can delete the machine to
    // re-place it. Best effort: the machine's own re-placement (ADR-0173)
    // does not depend on it.
    if let Some(refusal) = zone_refusal(&machine.spec, &pass.status)
        && let Err(e) =
            publish_zone_skip(&providers, &provider, &refusal, FIELD_MANAGER_ZONE_SKIPS).await
    {
        warn!(error = %e, "could not record the zone skip on the Provider");
    }
    Ok(Action::requeue(pass.requeue))
}

async fn patch_status(api: &Api<EC2Machine>, name: &str, status: &EC2MachineStatus) -> Result<()> {
    apply_status(api, name, FIELD_MANAGER_PROVIDER_EC2, status, true).await?;
    Ok(())
}

#[cfg(test)]
#[path = "ec2machine_tests.rs"]
mod ec2machine_tests;
