// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! An in-memory EC2 for unit tests (ADR-0174 Decision 4).
//!
//! It refuses what EC2 refused in the roadmap 24 phase 0 investigation, and what
//! the IAM policy shipped in `deploy/provider-ec2/` denies
//! (rules/testing.md, rule 1). Every refusal is the fault EC2 answers, run
//! through [`classify`], so a reconciler sees exactly the typed [`Error`] a
//! real call produces:
//!
//! - **A reused client token with different parameters**:
//!   `IdempotentParameterMismatch` (400). The whole parameter set is
//!   compared, as EC2 does; the same token and parameters return the first
//!   instance, even once capacity or quota has run out (trial, ADR-0174
//!   finding 1 and Decision 3).
//! - **A type not offered in the zone**: `Unsupported` (400), from the
//!   configured offerings ([`FakeEc2::set_offered`]) (ADR-0174 Decision 3,
//!   ADR-0173).
//! - **No capacity** for a (zone, type) pair:
//!   `InsufficientInstanceCapacity` (500), from
//!   [`FakeEc2::set_insufficient_capacity`] (ADR-0173).
//! - **The vCPU quota**: `VcpuLimitExceeded` (400) when the new instance's
//!   vCPUs (from the configured type table) plus those of every `pending`,
//!   `running` and `stopping` instance exceed [`FakeEc2::set_vcpu_quota`];
//!   a start is counted the same way. The trial's account had the default
//!   of 5 and raised it to 16 (ADR-0174 finding 8).
//! - **The shipped IAM policy's conditions**: `UnauthorizedOperation`
//!   (403) unless `MetadataOptions.HttpTokens=required`,
//!   `MetadataOptions.HttpPutResponseHopLimit=1`,
//!   `BlockDeviceMapping.1.Ebs.Encrypted=true`,
//!   `NetworkInterface.1.AssociatePublicIpAddress=false` and an `instance`
//!   tag specification carrying `banlieue-owner-uid`; and for any
//!   `IamInstanceProfile*` parameter (ADR-0174 finding 5, Decisions 3 and
//!   6). The trial's live run refused IMDSv1, hop limit 2, an untagged
//!   launch and a public IP this way. A denial comes before anything else,
//!   an idempotent retry included, as IAM is evaluated first.
//! - **User data over 16,384 raw bytes**, or not base64:
//!   `InvalidParameterValue` (400), measured after decoding, so it holds
//!   even for parameters that bypass the builder (trial).
//! - **Eventual consistency**: a fresh instance ID is
//!   `InvalidInstanceID.NotFound` on its first
//!   [`DEFAULT_VISIBILITY_DELAY`] describes, by ID or by tag
//!   ([`FakeEc2::set_visibility_delay`]); [`Ec2Api::describe_instance`]
//!   reads that as `Ok(None)` (trial, ADR-0174 Decision 2).
//! - **Throttling**: `RequestLimitExceeded` (503) for the next calls of any
//!   method ([`FakeEc2::throttle_next`]).
//! - **Lifecycle**: `IncorrectInstanceState` (400) for starting an instance
//!   that is `stopping`, `shutting-down` or `terminated` (a `pending` one
//!   answers `pending` and a `running` one `running`, as EC2 does), for stopping a `pending`, `shutting-down` or `terminated` one,
//!   and for the EK or the metadata endpoint of a `shutting-down` or
//!   `terminated` one. `InvalidInstanceID.NotFound` (400) for an unknown
//!   ID, `InvalidInstanceID.Malformed` (400) for an ID that is not
//!   `i-<hex>`.
//! - **NitroTPM**: `UnsupportedOperation` (400) for the EK of an instance
//!   whose type has no NitroTPM (ADR-0167). `InstanceTpmEkPub.NotFound`
//!   (400) for the EK of a `pending` instance, and for the first
//!   [`FakeEc2::set_ek_not_found_reads`] reads after each launch or start
//!   (none by default): EC2 answered not found for an instance that had
//!   just reached `running` and the key on the next read (ADR-0167
//!   Decision 1, seen live 2026-11-27).
//! - **Nitro Enclaves** (ADR-0187; each answer is EC2's own, from
//!   `RunInstances --dry-run` in `ca-central-1` on 2026-12-18):
//!   `InvalidParameterCombination` (400) for `EnclaveOptions.Enabled=true`
//!   with `HibernationOptions.Configured=true`, checked before the type, so
//!   it is the answer even on a type without enclaves; then
//!   `InvalidParameterValue` (400) for enclaves on a type whose
//!   [`InstanceTypeInfo::nitro_enclaves_supported`] is false (t3.small and
//!   m7i.large, the preset's two types, both answered this). Hibernation
//!   alone, and `EnclaveOptions.Enabled=false` on any type, are accepted.
//!   A launched instance records the option and describes show it
//!   ([`Instance::enclave_enabled`]), across stop and start.
//! - **Unknown names**: `InvalidParameterValue` (400) for a zone or an
//!   instance type the fake does not know at launch, `InvalidInstanceType`
//!   (400) for one asked of `DescribeInstanceTypes`, `MissingParameter`
//!   (400) without `ImageId`, `InstanceType`, `MinCount` or `MaxCount`.
//!
//! - **Images**: `DescribeImages` knows only the AMIs registered with
//!   [`FakeEc2::add_image`]; any other well-formed ID is
//!   `InvalidAMIID.NotFound` (400), which [`Ec2Api::describe_image`] reads
//!   as `Ok(None)`, as EC2 answers for an image that does not exist or
//!   that the caller may not see. An ID that is not `ami-<hex>` is refused
//!   before the call, as [`crate::Ec2Client`] refuses it.
//!
//! - **Volumes**: each launch creates the root volume, `in-use`, tagged
//!   with the request's `volume` tag specification and deleted with the
//!   instance when `BlockDeviceMapping.1.Ebs.DeleteOnTermination=true`
//!   (`deleting` on the next `DescribeVolumes` after the instance is
//!   `terminated` or gone, then vanished); otherwise it turns `available`.
//!   [`FakeEc2::attach_volume`] and [`FakeEc2::add_volume`] add others.
//!   `DeleteVolume` answers `VolumeInUse` (400) for an attached volume,
//!   `IncorrectState` (400) for one already `deleting`,
//!   `InvalidVolume.NotFound` (400) for one it does not know (which
//!   [`Ec2Api::delete_volume`] returns as [`Error::NotFound`]), and
//!   `UnauthorizedOperation` (403) for one without a `banlieue-provider`
//!   tag, which the shipped policy's `aws:ResourceTag/banlieue-provider`
//!   condition refuses. An ID that is not `vol-<hex>` is refused before the
//!   call, as [`crate::Ec2Client`] refuses it.
//! - **Service Quotas**: `GetServiceQuota` knows the quotas set with
//!   [`FakeEc2::set_service_quota`] ([`FakeEc2::set_vcpu_quota`] sets
//!   [`QUOTA_STANDARD`] too); any other well-formed code is
//!   `NoSuchResourceException` (400), which [`Ec2Api::ec2_service_quota`]
//!   reads as `Ok(None)`.
//! - **Sustained throttling**: every `RequestLimitExceeded` the fake answers
//!   is counted as [`crate::Ec2Client`] counts them, so
//!   [`Ec2Api::throttling_sustained`] turns true after
//!   [`crate::retry::SUSTAINED_THROTTLE_COUNT`] of them within the window;
//!   [`FakeEc2::reset_throttling`] stands for the window passing.
//!
//! - **Dedicated Hosts** (ADR-0196): codes from AWS's "Error codes" page,
//!   none of them seen live yet. `AllocateHosts` answers `HostLimitExceeded` at the quota
//!   of [`crate::host::host_quota_code`], `InsufficientHostCapacity` (500)
//!   in a zone out of capacity, `UnsupportedHostConfiguration` where the
//!   type is not offered, and `UnauthorizedOperation` for anything but one
//!   tagged `mac2-m2.metal` host with auto-placement and recovery off. A
//!   launch or a start on a host answers `InsufficientCapacityOnHost` when it
//!   is taken, `InvalidHostState` while it is scrubbed,
//!   `UnsupportedInstanceTypeOnHost` for another type, `ZonesMismatched` for
//!   another zone and `InvalidHostID.NotFound` once released. AWS lists
//!   `IncompatibleHostRequirements` and `UnavailableHostRequirements` without
//!   saying what causes either, so the fake answers them only when told to
//!   ([`FakeEc2::set_host_refusal`]). A stop or a terminate leaves the
//!   host `pending` ([`FakeEc2::set_host_scrub_describes`]). `ReleaseHosts`
//!   refuses an occupied host, a scrubbed one and one under 24 hours old
//!   ([`FakeEc2::age_host`]). **Assumed, for roadmap 28's phase 0 to
//!   confirm**: the code for the 24 hours and for a Mac launched without a
//!   host, that a host cannot be released while scrubbed, that a move to
//!   a host of another type or zone is refused by `ModifyInstancePlacement`
//!   and not by the start, and that the type is checked before the zone, and that Macs use no vCPU quota. Simpler than EC2: a released
//!   host stops counting against the quota at once.
//!
//! What EC2 allows, the fake allows: terminating an instance that is
//! already terminating, terminated or gone (`Ok(None)` once it has
//! vanished); stopping a `stopping` or `stopped` instance; disabling the
//! metadata endpoint twice; a tag search that lists `terminated` instances
//! until they vanish; changing an instance (stop, terminate, ...) while
//! describes do not show it yet, since EC2's delay is on reads.
//!
//! Lifecycle: a new instance is `pending`; a stop answers `stopping`, a
//! start `pending`, a terminate `shutting-down`; each settles (`running`,
//! `stopped`, `terminated`) on the describe after
//! [`FakeEc2::set_transition_describes`] describes (none by default). A
//! `terminated` instance is shown for [`DEFAULT_TERMINATED_DESCRIBES`]
//! describes ([`FakeEc2::set_terminated_describes`]), then vanishes, as
//! EC2 drops it after about an hour. A start boots a fresh console: the
//! ready line is gone until the guest writes it again (ADR-0175).
//!
//! Where the fake is stricter than EC2, it says so here: it requires
//! `Placement.AvailabilityZone` (`MissingParameter`), where EC2 would pick
//! a zone; banlieue always names one. Where it is simpler: the vCPU quota is
//! one number, where EC2 counts per instance family bucket; NitroTPM
//! depends on the type only, not also on the AMI's `TpmSupport`. Nitro
//! Enclaves depend on the type's flag alone: the parent's floor (two
//! physical cores, so one is left after the enclave's) is not checked
//! separately, since EC2 already reports the types below it `unsupported`
//! and refuses them on that flag.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use async_trait::async_trait;
use base64::Engine as _;

use crate::api::Ec2Api;
use crate::console::READY_MARKER;
use crate::error::{AwsFault, Error, Result, classify};
use crate::host::{self, AllocateHostRequest, Host};
use crate::instance::{self, EkKeyType, MAX_USER_DATA_BYTES, RunInstancesRequest, is_mac_type};
use crate::publish::ImageSummary;
use crate::quotas::{EC2_SERVICE_CODE, QUOTA_STANDARD, ServiceQuota, get_service_quota};
use crate::retry::Throttling;
use crate::tags::{TAG_OWNER_UID, TAG_PROVIDER, TagResourceType};
use crate::types::{
    AvailabilityZone, ImageInfo, Instance, InstanceState, InstanceTypeInfo, InstanceTypeOffering,
    TpmEkPub,
};
use crate::volume::{self, Volume, VolumeAttachment, VolumeState};

#[path = "fake_hosts.rs"]
mod hosts;

/// Describes that answer `InvalidInstanceID.NotFound` for a fresh instance
/// (seen once in the trial).
pub const DEFAULT_VISIBILITY_DELAY: u32 = 1;
/// Describes that still show a `terminated` instance before it vanishes.
pub const DEFAULT_TERMINATED_DESCRIBES: u32 = 3;

const HTTP_BAD_REQUEST: u16 = 400;
const HTTP_FORBIDDEN: u16 = 403;
const HTTP_INTERNAL_SERVER_ERROR: u16 = 500;
const HTTP_SERVICE_UNAVAILABLE: u16 = 503;

const CODE_IDEMPOTENT_MISMATCH: &str = "IdempotentParameterMismatch";
const CODE_UNSUPPORTED: &str = "Unsupported";
const CODE_INSUFFICIENT_CAPACITY: &str = "InsufficientInstanceCapacity";
const CODE_VCPU_LIMIT: &str = "VcpuLimitExceeded";
const CODE_UNAUTHORIZED: &str = "UnauthorizedOperation";
const CODE_INVALID_PARAMETER_VALUE: &str = "InvalidParameterValue";
const CODE_MISSING_PARAMETER: &str = "MissingParameter";
const CODE_INSTANCE_NOT_FOUND: &str = "InvalidInstanceID.NotFound";
const CODE_INSTANCE_MALFORMED: &str = "InvalidInstanceID.Malformed";
const CODE_THROTTLED: &str = "RequestLimitExceeded";
const CODE_INCORRECT_STATE: &str = "IncorrectInstanceState";
const CODE_UNSUPPORTED_OPERATION: &str = "UnsupportedOperation";
const CODE_INVALID_INSTANCE_TYPE: &str = "InvalidInstanceType";
const CODE_EK_NOT_FOUND: &str = "InstanceTpmEkPub.NotFound";
const CODE_IMAGE_NOT_FOUND: &str = "InvalidAMIID.NotFound";
const CODE_VOLUME_NOT_FOUND: &str = "InvalidVolume.NotFound";
const CODE_VOLUME_IN_USE: &str = "VolumeInUse";
const CODE_INCORRECT_VOLUME_STATE: &str = "IncorrectState";
const CODE_NO_SUCH_QUOTA: &str = "NoSuchResourceException";
const CODE_INVALID_PARAMETER_COMBINATION: &str = "InvalidParameterCombination";
/// EC2's answer to enclaves with hibernation (live dry-run, 2026-12-18).
const MESSAGE_ENCLAVE_WITH_HIBERNATION: &str = "You cannot enable Nitro Enclaves and hibernation on the same instance. Disable either Nitro Enclaves or hibernation and try again.";

const P_IMAGE_ID: &str = "ImageId";
const P_INSTANCE_TYPE: &str = "InstanceType";
const P_MIN_COUNT: &str = "MinCount";
const P_MAX_COUNT: &str = "MaxCount";
const P_CLIENT_TOKEN: &str = "ClientToken";
const P_USER_DATA: &str = "UserData";
const P_ZONE: &str = "Placement.AvailabilityZone";
const P_HOST_ID: &str = "Placement.HostId";
const P_HTTP_TOKENS: &str = "MetadataOptions.HttpTokens";
const P_HOP_LIMIT: &str = "MetadataOptions.HttpPutResponseHopLimit";
const P_HTTP_ENDPOINT: &str = "MetadataOptions.HttpEndpoint";
const P_ROOT_ENCRYPTED: &str = "BlockDeviceMapping.1.Ebs.Encrypted";
const P_ROOT_DELETE_ON_TERMINATION: &str = "BlockDeviceMapping.1.Ebs.DeleteOnTermination";
const P_PUBLIC_IP: &str = "NetworkInterface.1.AssociatePublicIpAddress";
const P_INSTANCE_PROFILE_PREFIX: &str = "IamInstanceProfile";
const P_ENCLAVE_ENABLED: &str = instance::P_ENCLAVE_ENABLED;
const P_HIBERNATION_CONFIGURED: &str = "HibernationOptions.Configured";
const P_TAG_SPECIFICATION_PREFIX: &str = "TagSpecification.";
const P_RESOURCE_TYPE_SUFFIX: &str = ".ResourceType";
/// What EC2 or the fake requires of every `RunInstances`.
const REQUIRED_PARAMS: [&str; 5] = [
    P_IMAGE_ID,
    P_INSTANCE_TYPE,
    P_MIN_COUNT,
    P_MAX_COUNT,
    P_ZONE,
];

const TRUE: &str = "true";
const FALSE: &str = "false";
const DISABLED: &str = "disabled";
const IMDS_TOKENS_REQUIRED: &str = "required";
const IMDS_HOP_LIMIT: &str = "1";
const ZONE_AVAILABLE: &str = "available";
const KEY_FORMAT_DER: &str = "der";

const INSTANCE_ID_PREFIX: &str = "i-";
const VOLUME_ID_PREFIX: &str = "vol-";
/// The first fake volume number, read as a volume ID rather than zeroes.
const FIRST_VOLUME_NUMBER: u64 = 0x0fa_4e00_0000_0001;
const ATTACHMENT_ATTACHED: &str = "attached";
/// EC2's current instance IDs: `i-` and 17 lowercase hex digits.
const INSTANCE_ID_HEX_DIGITS: usize = 17;
/// The first fake instance number; any value is fine, this one reads as an
/// instance ID rather than as zeroes.
const FIRST_INSTANCE_NUMBER: u64 = 0x0fa_4e00_0000_0001;
const REQUEST_ID_PREFIX: &str = "00000000-0000-4000-8000-";
/// Hex digits of the request ID's last UUID group.
const REQUEST_ID_SUFFIX_DIGITS: usize = 12;
/// AWS keeps the first four addresses of each subnet; the first instance
/// gets `.4`.
const FIRST_HOST_OCTET: u32 = 4;
/// Host octets above this wrap, so a long test cannot build an invalid
/// address.
const MAX_HOST_OCTET: u32 = 254;
const FAKE_SUBNET_PREFIX: &str = "10.0.0.";
const PRIVATE_DNS_SUFFIX: &str = "compute.internal";
/// What prefixes the derived EK input, so the bytes cannot pass for a key
/// derived any other way.
const FAKE_EK_DOMAIN: &[u8] = b"banlieue-fake-ek";
/// A kernel log line before the guest's own, as the serial console has.
const CONSOLE_BOOT_LINE: &str = "[    0.000000] Linux version 6.12.0 (fake)\r\n";
/// The kmsg timestamp the fake writes before the ready line.
const CONSOLE_READY_TIMESTAMP: &str = "[   12.345678] ";
const CONSOLE_LINE_END: &str = "\r\n";

/// The `ca-central-1` preset's zones: name and ID, as in the trial account.
const CA_CENTRAL_1_ZONES: [(&str, &str); 3] = [
    ("ca-central-1a", "cac1-az1"),
    ("ca-central-1b", "cac1-az2"),
    ("ca-central-1d", "cac1-az4"),
];
/// The preset's types and their memory in MiB, as `DescribeInstanceTypes`
/// reports them in `ca-central-1`.
const CA_CENTRAL_1_TYPES: [(&str, u64); 2] = [("t3.small", 2048), ("m7i.large", 8192)];
/// Both preset types have 2 default vCPUs: one core, two threads.
const PRESET_VCPUS: u32 = 2;
const PRESET_CORES: u32 = 1;
const PRESET_THREADS_PER_CORE: u32 = 2;
/// The trial's raised vCPU quota (`L-1216C47A`, default 5).
const PRESET_VCPU_QUOTA: u32 = 16;
const ARCH_X86_64: &str = "x86_64";
const NITRO_TPM_2_0: &str = "2.0";
const BOOT_MODE_LEGACY_BIOS: &str = "legacy-bios";
const BOOT_MODE_UEFI: &str = "uefi";

struct FakeVolume {
    zone_name: String,
    state: VolumeState,
    /// The instance it is attached to, if any.
    attached_to: Option<String>,
    delete_on_termination: bool,
    tags: BTreeMap<String, String>,
    /// A `deleting` volume is shown once, then vanishes.
    deleting_shown: bool,
}

impl FakeVolume {
    fn snapshot(&self, volume_id: &str) -> Volume {
        Volume {
            volume_id: volume_id.to_string(),
            state: self.state.clone(),
            zone_name: self.zone_name.clone(),
            attachments: self
                .attached_to
                .iter()
                .map(|instance_id| VolumeAttachment {
                    instance_id: instance_id.clone(),
                    state: ATTACHMENT_ATTACHED.to_string(),
                    delete_on_termination: self.delete_on_termination,
                })
                .collect(),
            tags: self.tags.clone(),
        }
    }
}

struct FakeInstance {
    instance_type: String,
    zone_name: String,
    state: InstanceState,
    tags: BTreeMap<String, String>,
    private_ip: String,
    launch_time: jiff::Timestamp,
    /// Describes left that answer not found (eventual consistency).
    hidden_describes: u32,
    /// Describes left that still show the transient state.
    transient_describes: u32,
    /// Describes that showed it `terminated`.
    terminated_shown: u32,
    /// Describes that showed it `running` since its last start.
    running_describes: u32,
    console_ready: bool,
    /// The instance status check passes, until the next start.
    status_check_ok: bool,
    imds_enabled: bool,
    /// EK reads left that answer not found since the last launch or start.
    ek_not_found_left: u32,
    /// The Dedicated Host it is on, or pinned to while stopped.
    host_id: Option<String>,
    /// Launched with `EnclaveOptions.Enabled=true`.
    enclave_enabled: bool,
}

impl FakeInstance {
    fn snapshot(&self, instance_id: &str) -> Instance {
        let terminated = self.state == InstanceState::Terminated;
        Instance {
            instance_id: instance_id.to_string(),
            state: self.state.clone(),
            private_ip: (!terminated).then(|| self.private_ip.clone()),
            private_dns_name: (!terminated)
                .then(|| private_dns_name(&self.private_ip, &self.zone_name)),
            zone_name: self.zone_name.clone(),
            launch_time: Some(self.launch_time),
            tags: self.tags.clone(),
            instance_type: self.instance_type.clone(),
            lifecycle: None,
            host_id: self.host_id.clone(),
            enclave_enabled: self.enclave_enabled,
        }
    }

    fn is_gone(&self) -> bool {
        self.state.is_gone()
    }

    /// Whether the instance counts against the vCPU quota: not on a host,
    /// which has its own.
    fn holds_vcpus(&self) -> bool {
        self.host_id.is_none()
            && matches!(
                self.state,
                InstanceState::Pending | InstanceState::Running | InstanceState::Stopping
            )
    }
}

/// What a client token was first used for.
struct TokenUse {
    instance_id: String,
    params: BTreeMap<String, String>,
}

#[derive(Default)]
struct State {
    zones: Vec<AvailabilityZone>,
    types: BTreeMap<String, InstanceTypeInfo>,
    /// Zone name to the instance types offered there.
    offerings: BTreeMap<String, BTreeSet<String>>,
    /// (zone name, instance type) pairs with no capacity.
    no_capacity: BTreeSet<(String, String)>,
    vcpu_quota: u32,
    throttle_remaining: u32,
    visibility_delay: u32,
    transition_describes: u32,
    terminated_describes: u32,
    console_ready_after: Option<u32>,
    ek_not_found_reads: u32,
    instances: BTreeMap<String, FakeInstance>,
    /// AMIs `DescribeImages` knows, by ID.
    images: BTreeMap<String, ImageInfo>,
    /// AMI name -> (AMI ID, tags), for [`Ec2Api::find_image_by_name`].
    image_names: BTreeMap<String, (String, BTreeMap<String, String>)>,
    tokens: BTreeMap<String, TokenUse>,
    volumes: BTreeMap<String, FakeVolume>,
    /// Service Quotas: quota code to its value.
    quotas: BTreeMap<String, f64>,
    /// Every throttled answer, as the real client counts them.
    throttling: Throttling,
    next_volume: u64,
    next_instance: u64,
    next_host: u32,
    next_request: u64,
    hosts: BTreeMap<String, hosts::FakeHost>,
    host_tokens: BTreeMap<String, hosts::HostTokenUse>,
    scrub_describes: u32,
    /// Describes that show a new host `pending` before it is `available`.
    new_host_describes: u32,
    next_dedicated_host: u64,
}

impl State {
    fn fault(&mut self, status: u16, code: &str, message: &str) -> Error {
        self.next_request += 1;
        let request_id = format!(
            "{REQUEST_ID_PREFIX}{:0width$x}",
            self.next_request,
            width = REQUEST_ID_SUFFIX_DIGITS
        );
        classify(AwsFault::new(status, code, message, &request_id))
    }

    fn bad_request(&mut self, code: &str, message: &str) -> Error {
        self.fault(HTTP_BAD_REQUEST, code, message)
    }

    /// Spends one throttled call, if any are left.
    fn throttle(&mut self) -> Result<()> {
        if self.throttle_remaining == 0 {
            return Ok(());
        }
        self.throttle_remaining -= 1;
        self.throttling.record_throttled(Instant::now());
        Err(self.fault(
            HTTP_SERVICE_UNAVAILABLE,
            CODE_THROTTLED,
            "Request limit exceeded.",
        ))
    }

    /// Refuses an ID that is not `i-<hex>`.
    fn check_id(&mut self, instance_id: &str) -> Result<()> {
        let well_formed = instance_id
            .strip_prefix(INSTANCE_ID_PREFIX)
            .is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()));
        if well_formed {
            return Ok(());
        }
        Err(self.bad_request(
            CODE_INSTANCE_MALFORMED,
            &format!("Invalid id: \"{instance_id}\""),
        ))
    }

    fn not_found(&mut self, instance_id: &str) -> Error {
        self.bad_request(
            CODE_INSTANCE_NOT_FOUND,
            &format!("The instance ID '{instance_id}' does not exist"),
        )
    }

    fn incorrect_state(&mut self, instance_id: &str, action: &str) -> Error {
        self.bad_request(
            CODE_INCORRECT_STATE,
            &format!(
                "The instance '{instance_id}' is not in a state from which it can be {action}."
            ),
        )
    }

    /// A known, well-formed instance, or the fault EC2 answers.
    fn instance(&mut self, instance_id: &str) -> Result<&mut FakeInstance> {
        self.check_id(instance_id)?;
        if !self.instances.contains_key(instance_id) {
            return Err(self.not_found(instance_id));
        }
        self.instances
            .get_mut(instance_id)
            .ok_or_else(|| Error::Decode(format!("{instance_id} vanished under the lock")))
    }

    fn vcpus_of(&self, instance_type: &str) -> u32 {
        self.types.get(instance_type).map_or(0, |t| t.default_vcpus)
    }

    fn vcpus_in_use(&self) -> u32 {
        self.instances
            .values()
            .filter(|i| i.holds_vcpus())
            .map(|i| self.vcpus_of(&i.instance_type))
            .sum()
    }

    /// Refuses `instance_type` when its vCPUs do not fit the quota.
    fn check_quota(&mut self, instance_type: &str) -> Result<()> {
        if self.vcpus_in_use() + self.vcpus_of(instance_type) <= self.vcpu_quota {
            return Ok(());
        }
        let message = format!(
            "You have requested more vCPU capacity than your current vCPU limit of {} allows for the instance bucket that the specified instance type belongs to. Please visit http://aws.amazon.com/contact-us/ec2-request to request an adjustment to this limit.",
            self.vcpu_quota
        );
        Err(self.bad_request(CODE_VCPU_LIMIT, &message))
    }

    /// One describe of `instance_id`: hidden while fresh, then its state,
    /// settling a transient one; `None` once it has vanished.
    fn observe(&mut self, instance_id: &str) -> Option<Instance> {
        let retention = self.terminated_describes;
        let console_after = self.console_ready_after;
        let instance = self.instances.get_mut(instance_id)?;
        if instance.hidden_describes > 0 {
            instance.hidden_describes -= 1;
            return None;
        }
        settle(instance);
        if instance.state == InstanceState::Terminated {
            if instance.terminated_shown >= retention {
                self.instances.remove(instance_id);
                return None;
            }
            instance.terminated_shown += 1;
        }
        if instance.state == InstanceState::Running {
            instance.running_describes += 1;
            if console_after.is_some_and(|n| instance.running_describes >= n) {
                instance.console_ready = true;
            }
        }
        Some(instance.snapshot(instance_id))
    }

    fn launch(&mut self, params: &BTreeMap<String, String>) -> String {
        let id = format!(
            "{INSTANCE_ID_PREFIX}{:0width$x}",
            FIRST_INSTANCE_NUMBER + self.next_instance,
            width = INSTANCE_ID_HEX_DIGITS
        );
        self.next_instance += 1;
        let host = FIRST_HOST_OCTET + self.next_host % (MAX_HOST_OCTET - FIRST_HOST_OCTET + 1);
        self.next_host += 1;
        let host_id = params.get(P_HOST_ID).cloned();
        if let Some(host_id) = &host_id {
            self.occupy_host(host_id, &id);
        }
        let imds_enabled = params.get(P_HTTP_ENDPOINT).is_none_or(|v| v != DISABLED);
        self.instances.insert(
            id.clone(),
            FakeInstance {
                instance_type: param(params, P_INSTANCE_TYPE).to_string(),
                zone_name: param(params, P_ZONE).to_string(),
                state: InstanceState::Pending,
                tags: instance_tags(params),
                private_ip: format!("{FAKE_SUBNET_PREFIX}{host}"),
                launch_time: jiff::Timestamp::now(),
                hidden_describes: self.visibility_delay,
                transient_describes: self.transition_describes,
                terminated_shown: 0,
                running_describes: 0,
                console_ready: false,
                status_check_ok: false,
                imds_enabled,
                ek_not_found_left: self.ek_not_found_reads,
                host_id,
                enclave_enabled: is_true(params, P_ENCLAVE_ENABLED),
            },
        );
        let root = FakeVolume {
            zone_name: param(params, P_ZONE).to_string(),
            state: VolumeState::InUse,
            attached_to: Some(id.clone()),
            delete_on_termination: param(params, P_ROOT_DELETE_ON_TERMINATION) == TRUE,
            tags: spec_tags(params, TagResourceType::Volume),
            deleting_shown: false,
        };
        self.insert_volume(root);
        id
    }

    fn insert_volume(&mut self, volume: FakeVolume) -> String {
        let id = format!(
            "{VOLUME_ID_PREFIX}{:0width$x}",
            FIRST_VOLUME_NUMBER + self.next_volume,
            width = INSTANCE_ID_HEX_DIGITS
        );
        self.next_volume += 1;
        self.volumes.insert(id.clone(), volume);
        id
    }

    /// Moves volumes on from their instances: one attached to an instance
    /// that is `terminated` or gone is `deleting` when it goes with it, and
    /// `available` (detached) otherwise.
    fn refresh_volumes(&mut self) {
        let Self {
            volumes, instances, ..
        } = self;
        for volume in volumes.values_mut() {
            let Some(instance_id) = volume.attached_to.clone() else {
                continue;
            };
            let ended = instances
                .get(&instance_id)
                .is_none_or(|i| i.state == InstanceState::Terminated);
            if !ended {
                continue;
            }
            volume.attached_to = None;
            volume.state = if volume.delete_on_termination {
                VolumeState::Deleting
            } else {
                VolumeState::Available
            };
        }
    }

    /// One describe of `volume_id`: a `deleting` volume shows once, then
    /// vanishes.
    fn observe_volume(&mut self, volume_id: &str) -> Option<Volume> {
        let volume = self.volumes.get_mut(volume_id)?;
        if volume.state == VolumeState::Deleting {
            if volume.deleting_shown {
                self.volumes.remove(volume_id);
                return None;
            }
            volume.deleting_shown = true;
        }
        Some(volume.snapshot(volume_id))
    }
}

/// Moves a transient state on, once its held describes are spent.
fn settle(instance: &mut FakeInstance) {
    let next = match instance.state {
        InstanceState::Pending => InstanceState::Running,
        InstanceState::Stopping => InstanceState::Stopped,
        InstanceState::ShuttingDown => InstanceState::Terminated,
        _ => return,
    };
    if instance.transient_describes > 0 {
        instance.transient_describes -= 1;
        return;
    }
    instance.state = next;
}

fn param<'a>(params: &'a BTreeMap<String, String>, key: &str) -> &'a str {
    params.get(key).map_or("", String::as_str)
}

/// Whether the Query boolean `key` is set to `true` (EC2 ignores case).
fn is_true(params: &BTreeMap<String, String>, key: &str) -> bool {
    param(params, key).eq_ignore_ascii_case(TRUE)
}

/// The tags of the request's `instance` tag specification.
fn instance_tags(params: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    spec_tags(params, TagResourceType::Instance)
}

/// The tags of the request's tag specification for `resource`.
fn spec_tags(
    params: &BTreeMap<String, String>,
    resource: TagResourceType,
) -> BTreeMap<String, String> {
    let Some(prefix) = params.iter().find_map(|(k, v)| {
        if v != resource.as_str() || !k.starts_with(P_TAG_SPECIFICATION_PREFIX) {
            return None;
        }
        k.strip_suffix(P_RESOURCE_TYPE_SUFFIX)
    }) else {
        return BTreeMap::new();
    };
    let mut tags = BTreeMap::new();
    for n in 1.. {
        let Some(key) = params.get(&format!("{prefix}.Tag.{n}.Key")) else {
            break;
        };
        let value = params
            .get(&format!("{prefix}.Tag.{n}.Value"))
            .cloned()
            .unwrap_or_default();
        tags.insert(key.clone(), value);
    }
    tags
}

/// The first condition of the shipped policy that `params` fails, if any.
fn policy_denial(params: &BTreeMap<String, String>) -> Option<&'static str> {
    if param(params, P_HTTP_TOKENS) != IMDS_TOKENS_REQUIRED {
        return Some("ec2:MetadataHttpTokens must be required");
    }
    if param(params, P_HOP_LIMIT) != IMDS_HOP_LIMIT {
        return Some("ec2:MetadataHttpPutResponseHopLimit must be 1");
    }
    if param(params, P_ROOT_ENCRYPTED) != TRUE {
        return Some("ec2:Encrypted must be true");
    }
    if param(params, P_PUBLIC_IP) != FALSE {
        return Some("ec2:AssociatePublicIpAddress must be false");
    }
    if !instance_tags(params).contains_key(TAG_OWNER_UID) {
        return Some("aws:RequestTag/banlieue-owner-uid is required on the instance");
    }
    if params
        .keys()
        .any(|k| k.starts_with(P_INSTANCE_PROFILE_PREFIX))
    {
        return Some("no instance profile may be passed");
    }
    None
}

/// EC2's private DNS form, `ip-10-0-0-4.<region>.compute.internal`, the
/// region being the zone name without its letter.
fn private_dns_name(private_ip: &str, zone_name: &str) -> String {
    let region = zone_name.trim_end_matches(|c: char| c.is_ascii_lowercase());
    format!(
        "ip-{}.{region}.{PRIVATE_DNS_SUFFIX}",
        private_ip.replace('.', "-")
    )
}

/// The fake EK: the SHA-256 of a fixed domain, the instance ID and the key
/// type. **These are not real keys**, nor DER `SubjectPublicKeyInfo`: they
/// are only distinct per instance and key type, and stable across stop and
/// start, as a real EK is.
fn fake_ek(instance_id: &str, key_type: EkKeyType) -> Vec<u8> {
    let mut input = FAKE_EK_DOMAIN.to_vec();
    input.push(0);
    input.extend_from_slice(instance_id.as_bytes());
    input.push(0);
    input.extend_from_slice(key_type.as_str().as_bytes());
    aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &input)
        .as_ref()
        .to_vec()
}

/// Required parameters, user data, names the region knows, and the Nitro
/// Enclaves rules.
fn check_parameters(s: &mut State, params: &BTreeMap<String, String>) -> Result<()> {
    if let Some(missing) = REQUIRED_PARAMS
        .into_iter()
        .find(|k| param(params, k).is_empty())
    {
        return Err(s.bad_request(
            CODE_MISSING_PARAMETER,
            &format!("The request must contain the parameter {missing}"),
        ));
    }
    if let Some(encoded) = params.get(P_USER_DATA) {
        let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(encoded) else {
            return Err(s.bad_request(
                CODE_INVALID_PARAMETER_VALUE,
                "Invalid BASE64 encoding of user data.",
            ));
        };
        if raw.len() > MAX_USER_DATA_BYTES {
            return Err(s.bad_request(
                CODE_INVALID_PARAMETER_VALUE,
                &format!("User data is limited to {MAX_USER_DATA_BYTES} bytes"),
            ));
        }
    }
    let zone = param(params, P_ZONE);
    if !s.zones.iter().any(|z| z.name == zone) {
        return Err(s.bad_request(
            CODE_INVALID_PARAMETER_VALUE,
            &format!("Invalid availability zone: [{zone}]"),
        ));
    }
    let instance_type = param(params, P_INSTANCE_TYPE);
    if !s.types.contains_key(instance_type) {
        return Err(s.bad_request(
            CODE_INVALID_PARAMETER_VALUE,
            &format!("Invalid value '{instance_type}' for InstanceType."),
        ));
    }
    check_enclave(s, params)
}

/// Nitro Enclaves: never with hibernation, and only on a type that reports
/// support, in the order EC2 checked them live.
fn check_enclave(s: &mut State, params: &BTreeMap<String, String>) -> Result<()> {
    if !is_true(params, P_ENCLAVE_ENABLED) {
        return Ok(());
    }
    if is_true(params, P_HIBERNATION_CONFIGURED) {
        return Err(s.bad_request(
            CODE_INVALID_PARAMETER_COMBINATION,
            MESSAGE_ENCLAVE_WITH_HIBERNATION,
        ));
    }
    let instance_type = param(params, P_INSTANCE_TYPE);
    let supported = s
        .types
        .get(instance_type)
        .is_some_and(|t| t.nitro_enclaves_supported);
    if supported {
        return Ok(());
    }
    Err(s.bad_request(
        CODE_INVALID_PARAMETER_VALUE,
        &format!(
            "You cannot enable Nitro Enclaves for \"{instance_type}\" instance types. Specify a supported instance type and try again."
        ),
    ))
}

/// Offering, capacity and quota for a new instance, or the host it names.
fn check_placement(s: &mut State, params: &BTreeMap<String, String>) -> Result<()> {
    let zone = param(params, P_ZONE).to_string();
    let instance_type = param(params, P_INSTANCE_TYPE).to_string();
    if let Some(host_id) = params.get(P_HOST_ID) {
        return s.check_host(host_id, &instance_type, &zone);
    }
    if is_mac_type(&instance_type) {
        return Err(s.bad_request(
            CODE_INVALID_PARAMETER_VALUE,
            &format!("(fake) {instance_type} runs only on a Dedicated Host"),
        ));
    }
    let offered_in: Vec<String> = s
        .zones
        .iter()
        .filter(|z| {
            s.offerings
                .get(&z.name)
                .is_some_and(|t| t.contains(&instance_type))
        })
        .map(|z| z.name.clone())
        .collect();
    if !offered_in.contains(&zone) {
        let message = format!(
            "Your requested instance type ({instance_type}) is not supported in your requested Availability Zone ({zone}). Please retry your request by not specifying an Availability Zone or choosing {}.",
            offered_in.join(", ")
        );
        return Err(s.bad_request(CODE_UNSUPPORTED, &message));
    }
    if s.no_capacity
        .contains(&(zone.clone(), instance_type.clone()))
    {
        let message = format!(
            "We currently do not have sufficient {instance_type} capacity in the Availability Zone you requested ({zone}). Our system will be working on provisioning additional capacity."
        );
        return Err(s.fault(
            HTTP_INTERNAL_SERVER_ERROR,
            CODE_INSUFFICIENT_CAPACITY,
            &message,
        ));
    }
    s.check_quota(&instance_type)
}

/// In-memory [`Ec2Api`] that refuses what EC2 refuses (see the module
/// docs).
pub struct FakeEc2 {
    state: Mutex<State>,
}

impl std::fmt::Debug for FakeEc2 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeEc2")
            .field("instances", &self.instance_count())
            .finish_non_exhaustive()
    }
}

impl Default for FakeEc2 {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeEc2 {
    /// A region with no zones, no instance types and a vCPU quota of 0.
    /// Configure it with [`Self::add_zone`], [`Self::add_instance_type`],
    /// [`Self::set_offered`] and [`Self::set_vcpu_quota`], or start from
    /// [`Self::ca_central_1`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                visibility_delay: DEFAULT_VISIBILITY_DELAY,
                terminated_describes: DEFAULT_TERMINATED_DESCRIBES,
                scrub_describes: hosts::DEFAULT_SCRUB_DESCRIBES,
                new_host_describes: 0,
                throttling: Throttling::default(),
                ..State::default()
            }),
        }
    }

    /// The trial's region: zones `ca-central-1a`, `-1b` and `-1d` (IDs
    /// `cac1-az1`, `-az2` and `-az4`); `t3.small` and `m7i.large` (2 vCPUs,
    /// `x86_64`, NitroTPM 2.0, legacy BIOS and UEFI, **no** Nitro Enclaves,
    /// as EC2 reports both) offered in all three; a vCPU quota of 16, as
    /// raised in the trial. Add an enclave-capable type (`m7i.xlarge`, 4
    /// vCPUs, say) with [`Self::add_instance_type`] to launch enclaves.
    #[must_use]
    pub fn ca_central_1() -> Self {
        let fake = Self::new();
        for (name, id) in CA_CENTRAL_1_ZONES {
            fake.add_zone(name, id);
        }
        for (instance_type, memory_mib) in CA_CENTRAL_1_TYPES {
            fake.add_instance_type(InstanceTypeInfo {
                instance_type: instance_type.to_string(),
                default_vcpus: PRESET_VCPUS,
                default_cores: PRESET_CORES,
                default_threads_per_core: PRESET_THREADS_PER_CORE,
                memory_mib,
                architectures: vec![ARCH_X86_64.to_string()],
                nitro_tpm_supported: true,
                nitro_tpm_versions: vec![NITRO_TPM_2_0.to_string()],
                boot_modes: vec![
                    BOOT_MODE_LEGACY_BIOS.to_string(),
                    BOOT_MODE_UEFI.to_string(),
                ],
                nitro_enclaves_supported: false,
            });
            for (zone, _) in CA_CENTRAL_1_ZONES {
                fake.set_offered(zone, instance_type, true);
            }
        }
        fake.set_vcpu_quota(PRESET_VCPU_QUOTA);
        fake
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A panicking test leaves the fake poisoned; the data is still usable.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The lock, after spending a throttled call if any are left.
    fn call(&self) -> Result<MutexGuard<'_, State>> {
        let mut s = self.lock();
        s.throttle()?;
        Ok(s)
    }

    // ----- configuration -------------------------------------------------

    /// Adds an `available` zone with its account name and global ID.
    pub fn add_zone(&self, name: &str, id: &str) {
        self.lock().zones.push(AvailabilityZone {
            name: name.to_string(),
            id: id.to_string(),
            state: ZONE_AVAILABLE.to_string(),
        });
    }

    /// Adds (or replaces) an instance type: its vCPUs count against the
    /// quota, its NitroTPM support decides [`Ec2Api::tpm_ek_pub`], and its
    /// Nitro Enclaves support whether an enclave launch is accepted.
    pub fn add_instance_type(&self, info: InstanceTypeInfo) {
        self.lock().types.insert(info.instance_type.clone(), info);
    }

    /// Registers an AMI under `name` with `tags`, as
    /// [`Ec2Api::describe_image`] and [`Ec2Api::find_image_by_name`] read it.
    pub fn add_named_image(&self, name: &str, tags: BTreeMap<String, String>, info: ImageInfo) {
        let mut s = self.lock();
        s.image_names
            .insert(name.to_string(), (info.image_id.clone(), tags));
        s.images.insert(info.image_id.clone(), info);
    }

    /// Registers (or replaces) an AMI for [`Ec2Api::describe_image`].
    pub fn add_image(&self, info: ImageInfo) {
        self.lock().images.insert(info.image_id.clone(), info);
    }

    /// Offers `instance_type` in zone `zone_name`, or withdraws it.
    pub fn set_offered(&self, zone_name: &str, instance_type: &str, offered: bool) {
        let mut s = self.lock();
        let types = s.offerings.entry(zone_name.to_string()).or_default();
        if offered {
            types.insert(instance_type.to_string());
            return;
        }
        types.remove(instance_type);
    }

    /// Runs zone `zone_name` out of capacity for `instance_type`, or
    /// restores it.
    pub fn set_insufficient_capacity(&self, zone_name: &str, instance_type: &str, short: bool) {
        let key = (zone_name.to_string(), instance_type.to_string());
        let mut s = self.lock();
        if short {
            s.no_capacity.insert(key);
            return;
        }
        s.no_capacity.remove(&key);
    }

    /// The account's vCPU quota for On-Demand instances, which launches and
    /// starts are checked against; also the [`QUOTA_STANDARD`] quota
    /// `GetServiceQuota` answers.
    pub fn set_vcpu_quota(&self, vcpus: u32) {
        let mut s = self.lock();
        s.vcpu_quota = vcpus;
        s.quotas
            .insert(QUOTA_STANDARD.to_string(), f64::from(vcpus));
    }

    /// The value `GetServiceQuota` answers for EC2's `quota_code` (launches
    /// are still checked against [`Self::set_vcpu_quota`] alone).
    pub fn set_service_quota(&self, quota_code: &str, value: f64) {
        self.lock().quotas.insert(quota_code.to_string(), value);
    }

    /// Forgets every throttled answer counted so far, as the sustained
    /// throttling window passing does.
    pub fn reset_throttling(&self) {
        self.lock().throttling.clear();
    }

    /// Attaches a new volume to `instance_id` (a data volume, say) with
    /// `tags`; it goes with the instance when `delete_on_termination`, and
    /// turns `available` otherwise. Returns its ID, or `None` for an
    /// instance the fake does not hold.
    pub fn attach_volume(
        &self,
        instance_id: &str,
        tags: BTreeMap<String, String>,
        delete_on_termination: bool,
    ) -> Option<String> {
        let mut s = self.lock();
        let zone_name = s.instances.get(instance_id)?.zone_name.clone();
        Some(s.insert_volume(FakeVolume {
            zone_name,
            state: VolumeState::InUse,
            attached_to: Some(instance_id.to_string()),
            delete_on_termination,
            tags,
            deleting_shown: false,
        }))
    }

    /// Adds an `available` volume in `zone_name` with `tags`, attached to
    /// nothing; returns its ID.
    pub fn add_volume(&self, zone_name: &str, tags: BTreeMap<String, String>) -> String {
        self.lock().insert_volume(FakeVolume {
            zone_name: zone_name.to_string(),
            state: VolumeState::Available,
            attached_to: None,
            delete_on_termination: false,
            tags,
            deleting_shown: false,
        })
    }

    /// The next `calls` calls, of any method, answer `RequestLimitExceeded`.
    pub fn throttle_next(&self, calls: u32) {
        self.lock().throttle_remaining = calls;
    }

    /// Describes that answer not found for instances launched from now on
    /// ([`DEFAULT_VISIBILITY_DELAY`] by default).
    pub fn set_visibility_delay(&self, describes: u32) {
        self.lock().visibility_delay = describes;
    }

    /// Describes that still show `pending`, `stopping` or `shutting-down`
    /// after the call that entered it, for transitions from now on (0 by
    /// default: the next describe shows the settled state).
    pub fn set_transition_describes(&self, describes: u32) {
        self.lock().transition_describes = describes;
    }

    /// Describes that show a `terminated` instance before it vanishes
    /// ([`DEFAULT_TERMINATED_DESCRIBES`] by default).
    pub fn set_terminated_describes(&self, describes: u32) {
        self.lock().terminated_describes = describes;
    }

    /// The guest writes its ready line after this many describes showing
    /// it `running` since its last start; `None` (the default) waits for
    /// [`Self::guest_reports_ready`].
    pub fn set_console_ready_after_describes(&self, describes: Option<u32>) {
        self.lock().console_ready_after = describes;
    }

    /// The first `reads` EK reads of an instance after each launch or start,
    /// once it is past `pending`, answer `InstanceTpmEkPub.NotFound`, as EC2
    /// did for an instance that had just reached `running` (ADR-0167
    /// Decision 1). 0 by default; applies to launches and starts from now
    /// on.
    pub fn set_ek_not_found_reads(&self, reads: u32) {
        self.lock().ek_not_found_reads = reads;
    }

    /// The guest wrote its ready line to `/dev/kmsg` (ADR-0175): the
    /// console now carries it, until the next start.
    pub fn guest_reports_ready(&self, instance_id: &str) {
        if let Some(instance) = self.lock().instances.get_mut(instance_id) {
            instance.console_ready = true;
        }
    }

    /// EC2's instance status check now passes, until the next start.
    pub fn passes_status_check(&self, instance_id: &str) {
        if let Some(instance) = self.lock().instances.get_mut(instance_id) {
            instance.status_check_ok = true;
        }
    }

    // ----- inspection ----------------------------------------------------

    /// Instances the fake holds, vanished ones excepted.
    #[must_use]
    pub fn instance_count(&self) -> usize {
        self.lock().instances.len()
    }

    /// The instance's state without a describe (nothing advances, nothing
    /// is hidden); `None` when unknown or vanished.
    #[must_use]
    pub fn peek_state(&self, instance_id: &str) -> Option<InstanceState> {
        self.lock()
            .instances
            .get(instance_id)
            .map(|i| i.state.clone())
    }

    /// The volume's state without a describe; `None` when unknown or
    /// vanished.
    #[must_use]
    pub fn peek_volume_state(&self, volume_id: &str) -> Option<VolumeState> {
        let mut s = self.lock();
        s.refresh_volumes();
        s.volumes.get(volume_id).map(|v| v.state.clone())
    }

    /// The IDs of the volumes the fake holds, vanished ones excepted.
    #[must_use]
    pub fn volume_ids(&self) -> Vec<String> {
        self.lock().volumes.keys().cloned().collect()
    }

    /// Whether the instance was launched with Nitro Enclaves, without a
    /// describe; `None` when unknown or vanished.
    #[must_use]
    pub fn peek_enclave_enabled(&self, instance_id: &str) -> Option<bool> {
        self.lock()
            .instances
            .get(instance_id)
            .map(|i| i.enclave_enabled)
    }

    /// Whether the instance's metadata endpoint is on; `None` when unknown
    /// or vanished.
    #[must_use]
    pub fn imds_enabled(&self, instance_id: &str) -> Option<bool> {
        self.lock()
            .instances
            .get(instance_id)
            .map(|i| i.imds_enabled)
    }

    // ----- RunInstances at the Query level -------------------------------

    /// `RunInstances` with these Query parameters, as EC2 receives them.
    /// [`Ec2Api::run_instance`] delegates here with
    /// [`RunInstancesRequest::to_params`]; tests call it directly to send
    /// what the builder never would, and see EC2 and the policy refuse it.
    ///
    /// # Errors
    /// Each launch refusal in the module docs, in EC2's order: throttling,
    /// the policy, the parameters, the client token, then offering,
    /// capacity and quota.
    pub fn run_instance_params(&self, params: &[(String, String)]) -> Result<String> {
        let params: BTreeMap<String, String> = params.iter().cloned().collect();
        let mut s = self.call()?;
        if let Some(reason) = policy_denial(&params) {
            let message = format!(
                "You are not authorized to perform this operation. Encoded authorization failure message: (fake) {reason}"
            );
            return Err(s.fault(HTTP_FORBIDDEN, CODE_UNAUTHORIZED, &message));
        }
        check_parameters(&mut s, &params)?;
        let token = param(&params, P_CLIENT_TOKEN).to_string();
        if let Some(used) = s.tokens.get(&token) {
            if used.params == params {
                return Ok(used.instance_id.clone());
            }
            return Err(s.bad_request(
                CODE_IDEMPOTENT_MISMATCH,
                "Arguments on this idempotent request are inconsistent with arguments used in previous request(s).",
            ));
        }
        check_placement(&mut s, &params)?;
        let id = s.launch(&params);
        if !token.is_empty() {
            s.tokens.insert(
                token,
                TokenUse {
                    instance_id: id.clone(),
                    params,
                },
            );
        }
        Ok(id)
    }
}

#[async_trait]
impl Ec2Api for FakeEc2 {
    async fn run_instance(&self, request: &RunInstancesRequest) -> Result<String> {
        let params = request.to_params()?;
        self.run_instance_params(&params)
    }

    async fn describe_instance(&self, instance_id: &str) -> Result<Option<Instance>> {
        instance::describe_instance(instance_id)?;
        let mut s = self.call()?;
        s.check_id(instance_id)?;
        Ok(s.observe(instance_id))
    }

    async fn find_instances_by_tag(&self, key: &str, value: &str) -> Result<Vec<Instance>> {
        instance::describe_instances_by_tag(key, value)?;
        let mut s = self.call()?;
        let ids: Vec<String> = s
            .instances
            .iter()
            .filter(|(_, i)| i.tags.get(key).is_some_and(|v| v == value))
            .map(|(id, _)| id.clone())
            .collect();
        Ok(ids.iter().filter_map(|id| s.observe(id)).collect())
    }

    async fn terminate_instance(&self, instance_id: &str) -> Result<Option<InstanceState>> {
        instance::terminate_instances(instance_id)?;
        let mut s = self.call()?;
        s.check_id(instance_id)?;
        let transition = s.transition_describes;
        let Some(instance) = s.instances.get_mut(instance_id) else {
            return Ok(None);
        };
        if !instance.is_gone() {
            instance.state = InstanceState::ShuttingDown;
            instance.transient_describes = transition;
        }
        Ok(Some(instance.state.clone()))
    }

    async fn stop_instance(&self, instance_id: &str) -> Result<InstanceState> {
        instance::stop_instances(instance_id)?;
        let mut s = self.call()?;
        let transition = s.transition_describes;
        let instance = s.instance(instance_id)?;
        match instance.state {
            InstanceState::Running => {
                instance.state = InstanceState::Stopping;
                instance.transient_describes = transition;
                Ok(InstanceState::Stopping)
            }
            InstanceState::Stopping | InstanceState::Stopped => Ok(instance.state.clone()),
            _ => Err(s.incorrect_state(instance_id, "stopped")),
        }
    }

    async fn start_instance(&self, instance_id: &str) -> Result<InstanceState> {
        instance::start_instances(instance_id)?;
        let mut s = self.call()?;
        let instance = s.instance(instance_id)?;
        let state = instance.state.clone();
        let instance_type = instance.instance_type.clone();
        let zone_name = instance.zone_name.clone();
        let host_id = instance.host_id.clone();
        match state {
            InstanceState::Pending => return Ok(InstanceState::Pending),
            InstanceState::Running => return Ok(InstanceState::Running),
            InstanceState::Stopped => {}
            _ => return Err(s.incorrect_state(instance_id, "started")),
        }
        match &host_id {
            Some(host_id) => {
                s.check_host(host_id, &instance_type, &zone_name)?;
                s.occupy_host(host_id, instance_id);
            }
            None => s.check_quota(&instance_type)?,
        }
        let transition = s.transition_describes;
        let ek_not_found = s.ek_not_found_reads;
        let instance = s.instance(instance_id)?;
        instance.ek_not_found_left = ek_not_found;
        instance.state = InstanceState::Pending;
        instance.transient_describes = transition;
        instance.launch_time = jiff::Timestamp::now();
        instance.running_describes = 0;
        instance.console_ready = false;
        instance.status_check_ok = false;
        Ok(InstanceState::Pending)
    }

    async fn console_output(&self, instance_id: &str) -> Result<String> {
        instance::get_console_output(instance_id)?;
        let mut s = self.call()?;
        let instance = s.instance(instance_id)?;
        // A Mac has no console output, whatever its guest writes (measured,
        // roadmap 28 phase 0).
        if !instance.console_ready || is_mac_type(&instance.instance_type) {
            return Ok(String::new());
        }
        Ok(format!(
            "{CONSOLE_BOOT_LINE}{CONSOLE_READY_TIMESTAMP}{READY_MARKER}{instance_id}{CONSOLE_LINE_END}"
        ))
    }

    async fn instance_reachable(&self, instance_id: &str) -> Result<bool> {
        instance::describe_instance_status(instance_id)?;
        let mut s = self.call()?;
        let instance = s.instance(instance_id)?;
        Ok(instance.state == InstanceState::Running && instance.status_check_ok)
    }

    async fn tpm_ek_pub(&self, instance_id: &str, key_type: EkKeyType) -> Result<TpmEkPub> {
        instance::get_instance_tpm_ek_pub(instance_id, key_type)?;
        let mut s = self.call()?;
        let instance = s.instance(instance_id)?;
        let gone = instance.is_gone();
        let pending = instance.state == InstanceState::Pending;
        let instance_type = instance.instance_type.clone();
        if gone {
            return Err(s.incorrect_state(instance_id, "queried"));
        }
        let supported = s
            .types
            .get(&instance_type)
            .is_some_and(|t| t.nitro_tpm_supported);
        if !supported {
            return Err(s.bad_request(
                CODE_UNSUPPORTED_OPERATION,
                &format!("The instance '{instance_id}' does not have NitroTPM enabled."),
            ));
        }
        let not_yet = pending || {
            let instance = s.instance(instance_id)?;
            let refuse = instance.ek_not_found_left > 0;
            instance.ek_not_found_left = instance.ek_not_found_left.saturating_sub(1);
            refuse
        };
        if not_yet {
            return Err(s.bad_request(
                CODE_EK_NOT_FOUND,
                &format!("The TPM EK public key for instance '{instance_id}' was not found."),
            ));
        }
        Ok(TpmEkPub {
            instance_id: instance_id.to_string(),
            key_type,
            key_format: KEY_FORMAT_DER.to_string(),
            key_value: fake_ek(instance_id, key_type),
        })
    }

    async fn disable_instance_metadata(&self, instance_id: &str) -> Result<()> {
        instance::disable_instance_metadata(instance_id)?;
        let mut s = self.call()?;
        if s.instance(instance_id)?.is_gone() {
            return Err(s.incorrect_state(instance_id, "modified"));
        }
        s.instance(instance_id)?.imds_enabled = false;
        Ok(())
    }

    async fn availability_zones(&self) -> Result<Vec<AvailabilityZone>> {
        let s = self.call()?;
        Ok(s.zones.clone())
    }

    async fn instance_type_offerings(
        &self,
        instance_types: &[String],
    ) -> Result<Vec<InstanceTypeOffering>> {
        instance::describe_instance_type_offerings(instance_types)?;
        let s = self.call()?;
        let mut offerings = Vec::new();
        for zone in &s.zones {
            let Some(offered) = s.offerings.get(&zone.name) else {
                continue;
            };
            offerings.extend(
                instance_types
                    .iter()
                    .filter(|t| offered.contains(*t))
                    .map(|t| InstanceTypeOffering {
                        instance_type: t.clone(),
                        location: zone.id.clone(),
                    }),
            );
        }
        Ok(offerings)
    }

    async fn instance_types(&self, instance_types: &[String]) -> Result<Vec<InstanceTypeInfo>> {
        instance::describe_instance_types(instance_types)?;
        let mut s = self.call()?;
        let unknown: Vec<String> = instance_types
            .iter()
            .filter(|t| !s.types.contains_key(*t))
            .cloned()
            .collect();
        if !unknown.is_empty() {
            let message = format!(
                "The following supplied instance types do not exist: [{}]",
                unknown.join(", ")
            );
            return Err(s.bad_request(CODE_INVALID_INSTANCE_TYPE, &message));
        }
        Ok(instance_types
            .iter()
            .filter_map(|t| s.types.get(t).cloned())
            .collect())
    }

    async fn find_image_by_name(&self, name: &str) -> Result<Option<ImageSummary>> {
        crate::publish::describe_images_by_name(name)?;
        let s = self.call()?;
        let Some((image_id, tags)) = s.image_names.get(name) else {
            return Ok(None);
        };
        let state = s
            .images
            .get(image_id)
            .map(|i| i.state.clone())
            .unwrap_or_default();
        Ok(Some(ImageSummary {
            image_id: image_id.clone(),
            name: name.to_string(),
            state,
            snapshot_id: None,
            tags: tags.clone(),
            description: String::new(),
        }))
    }

    async fn describe_image(&self, image_id: &str) -> Result<Option<ImageInfo>> {
        instance::describe_image(image_id)?;
        let mut s = self.call()?;
        if let Some(info) = s.images.get(image_id) {
            return Ok(Some(info.clone()));
        }
        let err = s.bad_request(
            CODE_IMAGE_NOT_FOUND,
            &format!("The image id '[{image_id}]' does not exist"),
        );
        if err.is_not_found() {
            return Ok(None);
        }
        Err(err)
    }

    async fn find_volumes_by_tag(&self, key: &str, value: &str) -> Result<Vec<Volume>> {
        volume::describe_volumes_by_tag(key, value)?;
        let mut s = self.call()?;
        s.refresh_volumes();
        let ids: Vec<String> = s
            .volumes
            .iter()
            .filter(|(_, v)| v.tags.get(key).is_some_and(|t| t == value))
            .map(|(id, _)| id.clone())
            .collect();
        Ok(ids.iter().filter_map(|id| s.observe_volume(id)).collect())
    }

    async fn delete_volume(&self, volume_id: &str) -> Result<()> {
        volume::delete_volume(volume_id)?;
        let mut s = self.call()?;
        s.refresh_volumes();
        let Some(volume) = s.volumes.get(volume_id) else {
            return Err(s.bad_request(
                CODE_VOLUME_NOT_FOUND,
                &format!("The volume '{volume_id}' does not exist."),
            ));
        };
        let tagged_for_a_provider = volume.tags.contains_key(TAG_PROVIDER);
        let attached = volume.attached_to.clone();
        let state = volume.state.clone();
        if !tagged_for_a_provider {
            return Err(s.fault(
                HTTP_FORBIDDEN,
                CODE_UNAUTHORIZED,
                "You are not authorized to perform this operation. Encoded authorization failure message: (fake) aws:ResourceTag/banlieue-provider must match",
            ));
        }
        if let Some(instance_id) = attached {
            return Err(s.bad_request(
                CODE_VOLUME_IN_USE,
                &format!("Volume {volume_id} is currently attached to {instance_id}"),
            ));
        }
        if !state.is_deletable() {
            return Err(s.bad_request(
                CODE_INCORRECT_VOLUME_STATE,
                &format!("The volume '{volume_id}' is '{}'", state.as_str()),
            ));
        }
        if let Some(volume) = s.volumes.get_mut(volume_id) {
            volume.state = VolumeState::Deleting;
        }
        Ok(())
    }

    async fn find_active_instances(&self) -> Result<Vec<Instance>> {
        let mut s = self.call()?;
        let ids: Vec<String> = s.instances.keys().cloned().collect();
        Ok(ids
            .iter()
            .filter_map(|id| s.observe(id))
            .filter(|i| {
                matches!(
                    i.state,
                    InstanceState::Pending | InstanceState::Running | InstanceState::Stopping
                )
            })
            .collect())
    }

    async fn ec2_service_quota(&self, quota_code: &str) -> Result<Option<ServiceQuota>> {
        get_service_quota(EC2_SERVICE_CODE, quota_code)?;
        let mut s = self.call()?;
        if let Some(value) = s.quotas.get(quota_code) {
            return Ok(Some(ServiceQuota {
                service_code: EC2_SERVICE_CODE.to_string(),
                quota_code: quota_code.to_string(),
                quota_name: format!("fake quota {quota_code}"),
                value: *value,
            }));
        }
        let err = s.bad_request(
            CODE_NO_SUCH_QUOTA,
            &format!("The request failed because the specified quota {quota_code} does not exist."),
        );
        if err.is_not_found() {
            return Ok(None);
        }
        Err(err)
    }

    async fn allocate_host(&self, request: &AllocateHostRequest) -> Result<String> {
        self.allocate_host_params(&request.to_request()?.params)
    }

    async fn find_hosts_by_tag(&self, key: &str, value: &str) -> Result<Vec<Host>> {
        host::describe_hosts_by_tag_key(key)?;
        instance::require("tag value", value)?;
        Ok(self.call()?.find_hosts(key, value))
    }

    async fn release_host(&self, host_id: &str) -> Result<()> {
        host::release_host(host_id)?;
        self.call()?.release(host_id)
    }

    async fn set_instance_host(&self, instance_id: &str, host_id: &str) -> Result<()> {
        host::modify_instance_host(instance_id, host_id)?;
        self.call()?.place(instance_id, host_id)
    }

    fn throttling_sustained(&self) -> bool {
        self.lock().throttling.is_sustained(Instant::now())
    }
}

#[cfg(test)]
#[path = "fake_tests.rs"]
mod fake_tests;
