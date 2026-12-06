// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `infrastructure.banlieue.io/v1alpha1` LambdaMicrovmMachine CRD (ADR-0169).
//!
//! banlieue's implementation of the CAPI v1beta2 InfraMachine contract for
//! AWS Lambda MicroVMs: Firecracker microVMs AWS operates, each restored
//! from the snapshot of a MicroVM image the `lambda-microvms` publisher built
//! (ADR-0168). Created by banlieue's main controller once a `VirtualMachine`
//! has been scheduled onto a `lambda-microvms` `Provider`, and reconciled by
//! that class's provider through the Lambda MicroVMs API.
//!
//! # Shape
//!
//! Fully resolved, like
//! [`EC2Machine`](super::ec2_machine::EC2Machine): the image ARN and version
//! for the class's size, the size itself, the run hook payload and the
//! egress connectors are chosen by the controller from the `VMImage` row and
//! the `Provider`'s mappings, so the provider interprets none of them. A
//! launch is one `RunMicrovm` with a client token derived from the object's
//! UID (ADR-0169 Decision 3).
//!
//! A MicroVM has no disk of its own, no vTPM, no address banlieue chooses and
//! no user data beyond the run hook payload: none of those has a field here.
//! It lives at most eight hours and is never relaunched in place; how it
//! ended is `status.terminationReason`.

use crate::aws;
use crate::common::*;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};
use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The provider class whose machines this kind is (ADR-0169 Decision 1).
pub const PROVIDER_CLASS: &str = "lambda-microvms";

/// URI scheme of a Lambda MicroVM's `providerID`.
pub const PROVIDER_ID_SCHEME: &str = "lambda-microvms";

/// `lambda-microvms:///`, the prefix of every Lambda MicroVM `providerID`.
const PROVIDER_ID_PREFIX: &str = "lambda-microvms:///";

/// The MicroVM sizes: baseline memory in MiB, fixed when the image is built
/// (ADR-0168 Decision 8). vCPU follows memory.
pub const SIZES_MIB: [u32; 5] = [512, 1024, 2048, 4096, 8192];

/// Baseline memory per baseline vCPU, MiB: half a vCPU per GiB.
pub const BASELINE_MIB_PER_VCPU: u32 = 2048;

/// A MicroVM bursts to this multiple of its baseline vCPU and memory.
pub const BURST_FACTOR: u32 = 4;

/// Longest run hook payload, in characters: measured, 4096 are delivered
/// intact and 5000 are refused (ADR-0168).
pub const MAX_RUN_HOOK_PAYLOAD_CHARS: usize = 4096;

/// Shortest maximum duration the service accepts, seconds.
pub const MIN_MAXIMUM_DURATION_SECONDS: u32 = 1;

/// Longest a MicroVM lives, seconds: eight hours. Also the default when the
/// class sets no shorter lifetime.
pub const MAX_MAXIMUM_DURATION_SECONDS: u32 = 28_800;

/// Most egress network connectors on one machine: one per interface a
/// `VMClass` may declare.
pub const MAX_EGRESS_NETWORK_CONNECTORS: usize = 16;

/// Longest image version recorded.
pub const MAX_IMAGE_VERSION_LEN: usize = 64;

/// Whether `size` is one of [`SIZES_MIB`].
#[must_use]
pub fn is_size(size: u32) -> bool {
    SIZES_MIB.contains(&size)
}

/// The peak a MicroVM of `size` bursts to, as (vCPUs, memory in MiB), or
/// `None` when `size` is not one of [`SIZES_MIB`]. Half a vCPU per GiB of
/// baseline memory, bursting to [`BURST_FACTOR`] times both
/// (ADR-0169 Decision 1).
#[must_use]
pub fn size_peak(size: u32) -> Option<(u32, u32)> {
    if !is_size(size) {
        return None;
    }
    let peak_memory = size * BURST_FACTOR;
    Some((peak_memory / BASELINE_MIB_PER_VCPU, peak_memory))
}

/// Whether a `VMClass` of `cpus` vCPUs and `memory_mib` MiB fits a MicroVM
/// of `size`: both at most the size's peak. A mapping that does not fit is
/// refused on the `Provider` (ADR-0169 Decision 1).
#[must_use]
pub fn size_fits(size: u32, cpus: u32, memory_mib: u32) -> bool {
    size_peak(size)
        .is_some_and(|(peak_cpus, peak_memory)| cpus <= peak_cpus && memory_mib <= peak_memory)
}

/// Whether `id` is a MicroVM ID banlieue records: non-empty ASCII letters,
/// digits, `-` and `_`.
fn is_microvm_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The `providerID` of a Lambda MicroVM:
/// `lambda-microvms:///<region>/<microvmId>` (ADR-0169 Decision 2).
#[must_use]
pub fn lambda_microvm_provider_id(region: &str, microvm_id: &str) -> String {
    format!("{PROVIDER_ID_SCHEME}:///{region}/{microvm_id}")
}

/// The region and MicroVM ID of a Lambda MicroVM `providerID`, or `None`
/// when `provider_id` is not `lambda-microvms:///<region>/<microvmId>` with a
/// region and an ID of the right shape.
#[must_use]
pub fn parse_lambda_microvm_provider_id(provider_id: &str) -> Option<(&str, &str)> {
    let rest = provider_id.strip_prefix(PROVIDER_ID_PREFIX)?;
    let (region, microvm_id) = rest.split_once('/')?;
    if !aws::is_region(region) || !is_microvm_id(microvm_id) {
        return None;
    }
    Some((region, microvm_id))
}

fn default_maximum_duration_seconds() -> u32 {
    MAX_MAXIMUM_DURATION_SECONDS
}

#[derive(CustomResource, Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "infrastructure.banlieue.io",
    version = "v1alpha1",
    kind = "LambdaMicrovmMachine",
    plural = "lambdamicrovmmachines",
    shortname = "lmvm",
    namespaced,
    status = "LambdaMicrovmMachineStatus",
    derive = "PartialEq",
    printcolumn = r#"{"name":"Provider","type":"string","jsonPath":".spec.providerRef.name"}"#,
    printcolumn = r#"{"name":"Size","type":"integer","jsonPath":".spec.size"}"#,
    printcolumn = r#"{"name":"Provisioned","type":"boolean","jsonPath":".status.initialization.provisioned"}"#,
    printcolumn = r#"{"name":"State","type":"string","jsonPath":".status.state"}"#,
    printcolumn = r#"{"name":"Power","type":"string","jsonPath":".status.observedPowerState"}"#,
    printcolumn = r#"{"name":"Expires","type":"date","jsonPath":".status.expiresAt"}"#,
    printcolumn = r#"{"name":"ProviderID","type":"string","jsonPath":".spec.providerID","priority":1}"#,
    printcolumn = r#"{"name":"Age","type":"date","jsonPath":".metadata.creationTimestamp"}"#
)]
#[serde(rename_all = "camelCase")]
/// LambdaMicrovmMachine: the concrete, scheduled request for one AWS Lambda
/// MicroVM.
///
/// You normally do not create this by hand: banlieue's controller does,
/// owned by the `VirtualMachine` it was scheduled from, and the
/// `lambda-microvms` provider launches the MicroVM and reports CAPI-shaped
/// status.
pub struct LambdaMicrovmMachineSpec {
    // ------------------------------------------------------------------
    // CAPI v1beta2 contract fields
    // ------------------------------------------------------------------
    /// CAPI contract: Provider ID. Format:
    /// `lambda-microvms:///<region>/<microvmId>`. Set once by the provider
    /// when `RunMicrovm` returned the MicroVM's ID.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "providerID"
    )]
    pub provider_id: Option<String>,

    /// CAPI contract (optional): failure domain placement, the `Provider`'s
    /// one failure domain, its region. Immutable: a machine is placed once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("x-kubernetes-validations" = [{
        "rule": "self == oldSelf",
        "message": "failureDomain is immutable",
    }]))]
    pub failure_domain: Option<String>,

    // ------------------------------------------------------------------
    // banlieue / Lambda MicroVMs-specific
    // ------------------------------------------------------------------
    /// The `Provider` whose connection names the region, the role to assume,
    /// and the execution role, key and idle policy every launch carries.
    pub provider_ref: ProviderReference,

    /// The MicroVM image to launch, from the `VMImage` row's entry for this
    /// machine's size: published by banlieue, or a hand-published `Template`.
    /// Unqualified; the version is `imageVersion`.
    #[schemars(pattern(aws::MICROVM_IMAGE_ARN_PATTERN))]
    pub image_arn: String,

    /// The image version to launch, from the same row entry. A rebuilt
    /// context is a new version of the same image, never an overwrite.
    #[schemars(length(min = 1, max = MAX_IMAGE_VERSION_LEN))]
    pub image_version: String,

    /// The size, baseline memory in MiB, mapped from the `VMClass` by the
    /// `Provider`'s `instanceSizes`: 512, 1024, 2048, 4096 or 8192. A
    /// property of the image, not of the launch: it says which of the
    /// image's per-size entries `imageArn` is.
    #[schemars(extend("enum" = SIZES_MIB))]
    pub size: u32,

    /// The payload the guest's `/run` hook receives: the `VirtualMachine`'s
    /// `userData`, resolved by `banlieue-controller`. At most 4096
    /// characters. The provider reads no Secret or ConfigMap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = MAX_RUN_HOOK_PAYLOAD_CHARS))]
    pub run_hook_payload: Option<String>,

    /// How long the MicroVM may live, seconds, 1 to 28800: the class's
    /// lifetime when it sets one, else 28800 (eight hours, the service's
    /// ceiling). The service terminates it then, and the machine reports
    /// `Expired`. Suspended time counts.
    #[serde(default = "default_maximum_duration_seconds")]
    #[schemars(range(min = MIN_MAXIMUM_DURATION_SECONDS, max = MAX_MAXIMUM_DURATION_SECONDS))]
    pub maximum_duration_seconds: u32,

    /// VPC egress network connectors, from the `Provider`'s network class
    /// mapping. Empty: the service's default egress (the internet). At most
    /// one is the default route.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(
        length(max = MAX_EGRESS_NETWORK_CONNECTORS),
        extend("x-kubernetes-validations" = [{
            "rule": "self.filter(c, has(c.defaultRoute) && c.defaultRoute).size() <= 1",
            "message": "at most one egress network connector is the default route",
        }])
    )]
    pub egress_network_connectors: Vec<LambdaMicrovmEgressConnector>,

    /// Desired power state, resolved from the parent `VirtualMachine`:
    /// `PoweredOn` or `Suspended`. `Suspended` suspends a running MicroVM
    /// (memory kept; storage billed, not compute) and `PoweredOn` resumes a
    /// suspended one. `PoweredOff` is refused: a MicroVM cannot be stopped,
    /// only suspended or terminated.
    #[serde(default)]
    #[schemars(extend("x-kubernetes-validations" = [{
        "rule": "self != 'PoweredOff'",
        "message": "desiredPowerState PoweredOff is not supported by Lambda MicroVMs; use Suspended",
    }]))]
    pub desired_power_state: PowerState,
}

/// One VPC egress network connector a MicroVM is launched with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LambdaMicrovmEgressConnector {
    /// The connector's ARN, from the network class's `target`.
    #[schemars(pattern(aws::REGIONAL_ARN_PATTERN))]
    pub arn: String,

    /// Whether this connector carries the MicroVM's default route.
    #[serde(default, skip_serializing_if = "is_false")]
    pub default_route: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl LambdaMicrovmMachineSpec {
    /// Checks every rule the schema states: an image ARN and version of the
    /// right shape, a size that is one of [`SIZES_MIB`], a run hook payload
    /// of at most [`MAX_RUN_HOOK_PAYLOAD_CHARS`] characters, a maximum
    /// duration in range, no `PoweredOff`, and connectors of the right shape
    /// with at most one default route.
    ///
    /// # Errors
    /// A human-readable reason for the first rule broken.
    pub fn validate(&self) -> Result<(), String> {
        if !aws::is_microvm_image_arn(&self.image_arn) {
            return Err(format!(
                "imageArn {:?} is not a MicroVM image ARN (arn:aws:lambda:<region>:<account>:microvm-image:<name>)",
                self.image_arn
            ));
        }
        if self.image_version.is_empty() || self.image_version.len() > MAX_IMAGE_VERSION_LEN {
            return Err(format!(
                "imageVersion must be 1 to {MAX_IMAGE_VERSION_LEN} characters"
            ));
        }
        if !is_size(self.size) {
            return Err(format!(
                "size {} is not a MicroVM size (one of {SIZES_MIB:?} MiB)",
                self.size
            ));
        }
        if let Some(payload) = &self.run_hook_payload
            && payload.chars().count() > MAX_RUN_HOOK_PAYLOAD_CHARS
        {
            return Err(format!(
                "runHookPayload is {} characters; Lambda MicroVMs allows {MAX_RUN_HOOK_PAYLOAD_CHARS}",
                payload.chars().count()
            ));
        }
        if !(MIN_MAXIMUM_DURATION_SECONDS..=MAX_MAXIMUM_DURATION_SECONDS)
            .contains(&self.maximum_duration_seconds)
        {
            return Err(format!(
                "maximumDurationSeconds must be between {MIN_MAXIMUM_DURATION_SECONDS} and {MAX_MAXIMUM_DURATION_SECONDS}"
            ));
        }
        if self.desired_power_state == PowerState::PoweredOff {
            return Err(
                "desiredPowerState PoweredOff is not supported by Lambda MicroVMs; use Suspended"
                    .to_string(),
            );
        }
        self.validate_connectors()
    }

    /// The egress connector rules of [`Self::validate`].
    fn validate_connectors(&self) -> Result<(), String> {
        if self.egress_network_connectors.len() > MAX_EGRESS_NETWORK_CONNECTORS {
            return Err(format!(
                "egressNetworkConnectors: at most {MAX_EGRESS_NETWORK_CONNECTORS}"
            ));
        }
        if let Some(bad) = self
            .egress_network_connectors
            .iter()
            .find(|c| !aws::is_regional_arn(&c.arn))
        {
            return Err(format!(
                "egressNetworkConnectors: {:?} is not a network connector ARN",
                bad.arn
            ));
        }
        let default_routes = self
            .egress_network_connectors
            .iter()
            .filter(|c| c.default_route)
            .count();
        if default_routes > 1 {
            return Err(
                "egressNetworkConnectors: at most one connector is the default route".to_string(),
            );
        }
        Ok(())
    }
}

/// Why a MicroVM ended (ADR-0169 Decision 2). A terminated machine is never
/// relaunched in place: its owner (a pool, or a person) decides what next.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum LambdaMicrovmTerminationReason {
    /// The maximum duration was reached and the service terminated it. Not a
    /// failure: a pool refills as for a reaped member.
    Expired,
    /// banlieue terminated it (the machine was deleted).
    Deleted,
    /// It went from `PENDING` to terminating without reaching `RUNNING`: the
    /// guest's `/run` hook did not answer 200.
    RunHookFailed,
    /// Anything else; the service's `stateReason` is in the condition
    /// message.
    Failed,
}

impl LambdaMicrovmTerminationReason {
    /// The wire value, for condition reasons and logs.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Expired => "Expired",
            Self::Deleted => "Deleted",
            Self::RunHookFailed => "RunHookFailed",
            Self::Failed => "Failed",
        }
    }
}

/// Observed state of a LambdaMicrovmMachine, shaped to the CAPI v1beta2
/// InfraMachine status contract. The non-contract fields mean what they mean
/// on the siblings, so the controller's status mirror treats backends alike.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LambdaMicrovmMachineStatus {
    /// CAPI contract field.
    #[serde(default)]
    pub initialization: InitializationStatus,

    /// CAPI contract field (optional): one `ExternalDNS` address, the
    /// MicroVM's endpoint host. Reaching it needs a token banlieue does not
    /// mint (ADR-0168 Decision 3).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addresses: Vec<MachineAddress>,

    /// The MicroVM's ID, recorded as soon as `RunMicrovm` returned it. A
    /// MicroVM cannot be tagged, so this is how the provider finds it again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microvm_id: Option<String>,

    /// The service's state, as last read (`PENDING`, `RUNNING`,
    /// `SUSPENDING`, `SUSPENDED`, `TERMINATING`, `TERMINATED`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,

    /// The service's reason for `state`, when it gives one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_reason: Option<String>,

    /// When the MicroVM started, as the service reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<Time>,

    /// When the service will terminate it: `startedAt` plus
    /// `spec.maximumDurationSeconds`. Mirrored onto the `VirtualMachine`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Time>,

    /// Why the MicroVM ended. Unset while it lives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub termination_reason: Option<LambdaMicrovmTerminationReason>,

    /// The MicroVM's last observed power state: `PoweredOn` while
    /// `RUNNING`, `Suspended` while `SUSPENDED`. A suspended machine stays
    /// `GuestReady`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_power_state: Option<PowerState>,

    /// Consecutive failed launches of this generation (quota or capacity),
    /// with the shared back-off (ADR-0158 Decision 7). Reset when the
    /// MicroVM exists.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub create_failures: u32,

    /// Standard Kubernetes conditions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend(
        "x-kubernetes-list-type" = "map",
        "x-kubernetes-list-map-keys" = ["type"],
    ))]
    pub conditions: Vec<Condition>,

    /// The `metadata.generation` this status was computed from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
}

// ----------------------------------------------------------------------
// LambdaMicrovmMachineTemplate: required by CAPI for MachineDeployment use
// ----------------------------------------------------------------------

#[derive(CustomResource, Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "infrastructure.banlieue.io",
    version = "v1alpha1",
    kind = "LambdaMicrovmMachineTemplate",
    plural = "lambdamicrovmmachinetemplates",
    shortname = "lmvmt",
    namespaced,
    derive = "PartialEq"
)]
#[serde(rename_all = "camelCase")]
/// LambdaMicrovmMachineTemplate: a stamped-out LambdaMicrovmMachine spec.
///
/// CAPI requires an InfraMachineTemplate for every InfraMachine kind.
/// banlieue ships it for contract completeness; a MicroVM is a sandbox pool
/// member, not a Kubernetes node, and standalone VirtualMachine users do not
/// need it.
pub struct LambdaMicrovmMachineTemplateSpec {
    /// The spec stamped into every machine created from this template.
    pub template: LambdaMicrovmMachineTemplateResource,
}

/// Wrapper matching CAPI's `template: { spec: {...} }` shape.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LambdaMicrovmMachineTemplateResource {
    /// The LambdaMicrovmMachine spec for machines created from this template.
    pub spec: LambdaMicrovmMachineSpec,
}

#[cfg(test)]
#[path = "lambda_microvm_machine_tests.rs"]
mod lambda_microvm_machine_tests;
