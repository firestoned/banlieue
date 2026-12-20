// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Dedicated Hosts, which EC2 Mac instances run on (ADR-0196).
//!
//! A host is what AWS bills for a Mac, from its allocation to its release,
//! so every mistake here costs money. Three things follow:
//!
//! - [`AllocateHostRequest`] cannot ask for more than one host, for
//!   auto-placement (which lets any launch in the account take the host), or
//!   for host recovery or maintenance (which let AWS replace the host). None
//!   is a field. A request without the `banlieue-provider` tag is refused: a
//!   host nothing can find is a host nothing releases.
//! - [`parse_release_hosts`] reads the body: `ReleaseHosts` answers HTTP 200
//!   for a host it did **not** release, and lists the reason inside.
//! - [`describe_hosts_by_tag_key`] filters on the tag's key only, the one
//!   tag filter `DescribeHosts` documents. The caller
//!   ([`crate::Ec2Api::find_hosts_by_tag`]) compares the value.
//!
//! Every query and element name was checked against the EC2 API reference
//! (`AllocateHosts`, `DescribeHosts`, `ReleaseHosts`,
//! `ModifyInstancePlacement`, `Host`, `HostInstance`), read 2026-12-20.
//! Nothing here has run against a live host yet (roadmap 28, phase 0).

use std::collections::BTreeMap;
use std::time::Duration;

use jiff::Timestamp;
use serde::Deserialize;

use crate::error::{AwsFault, Error, Result, classify};
use crate::instance::{
    Ec2Request, P_INSTANCE_ID, hashed_token, is_resource_id, require, validate_client_token,
};
use crate::tags::{TAG_PROVIDER, TagResourceType, tag_specification_params};
use crate::types::{Items, RawTag, decode, non_empty};

/// `AllocateHosts`.
pub const ACTION_ALLOCATE_HOSTS: &str = "AllocateHosts";
/// `DescribeHosts`.
pub const ACTION_DESCRIBE_HOSTS: &str = "DescribeHosts";
/// `ReleaseHosts`.
pub const ACTION_RELEASE_HOSTS: &str = "ReleaseHosts";
/// `ModifyInstancePlacement`.
pub const ACTION_MODIFY_INSTANCE_PLACEMENT: &str = "ModifyInstancePlacement";

/// The least time a Mac host is allocated: AWS refuses its release earlier.
pub const MAC_HOST_MIN_ALLOCATION: Duration = Duration::from_secs(24 * 60 * 60);
/// Service Quotas' code for "Running Dedicated mac2-m2 Hosts".
pub const QUOTA_MAC2_M2_HOSTS: &str = "L-B90B5B66";
/// The Mac type offered in `ca-central-1`.
pub const MAC2_M2_METAL: &str = "mac2-m2.metal";

/// `Tenancy` and `Affinity` of an instance on a named host.
pub(crate) const PLACEMENT_HOST: &str = "host";

const HOST_ID_PREFIX: &str = "h-";
/// The only number of hosts banlieue allocates per call.
const HOST_QUANTITY: &str = "1";
const OFF: &str = "off";
const FILTER_TAG_KEY: &str = "tag-key";
/// Keeps an allocation's hashed token apart from a launch's.
const ALLOCATION_TOKEN_DOMAIN: &str = "allocate-host";
/// The status a refused release is classified with: EC2 answers 200 for the
/// call and reports each host's failure in the body.
const HTTP_BAD_REQUEST: u16 = 400;

const STATE_AVAILABLE: &str = "available";
const STATE_UNDER_ASSESSMENT: &str = "under-assessment";
const STATE_PERMANENT_FAILURE: &str = "permanent-failure";
const STATE_RELEASED: &str = "released";
const STATE_RELEASED_PERMANENT_FAILURE: &str = "released-permanent-failure";
const STATE_PENDING: &str = "pending";
const STATE_CONFIGURING: &str = "configuring";

/// A Dedicated Host's state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostState {
    /// `available`: healthy. An occupied host is `available` too; see
    /// [`Host::is_vacant`].
    Available,
    /// `under-assessment`: AWS is checking a suspected failure.
    UnderAssessment,
    /// `permanent-failure`.
    PermanentFailure,
    /// `released`: no longer ours, still listed for a while.
    Released,
    /// `released-permanent-failure`.
    ReleasedPermanentFailure,
    /// `pending`: being scrubbed after a Mac stopped or terminated. Unbilled.
    Pending,
    /// `configuring`.
    Configuring,
    /// A name EC2 does not document (yet), kept as given.
    Other(String),
}

impl HostState {
    /// The state for EC2's name.
    #[must_use]
    pub fn parse(name: &str) -> Self {
        match name {
            STATE_AVAILABLE => Self::Available,
            STATE_UNDER_ASSESSMENT => Self::UnderAssessment,
            STATE_PERMANENT_FAILURE => Self::PermanentFailure,
            STATE_RELEASED => Self::Released,
            STATE_RELEASED_PERMANENT_FAILURE => Self::ReleasedPermanentFailure,
            STATE_PENDING => Self::Pending,
            STATE_CONFIGURING => Self::Configuring,
            other => Self::Other(other.to_string()),
        }
    }

    /// EC2's name for the state.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Available => STATE_AVAILABLE,
            Self::UnderAssessment => STATE_UNDER_ASSESSMENT,
            Self::PermanentFailure => STATE_PERMANENT_FAILURE,
            Self::Released => STATE_RELEASED,
            Self::ReleasedPermanentFailure => STATE_RELEASED_PERMANENT_FAILURE,
            Self::Pending => STATE_PENDING,
            Self::Configuring => STATE_CONFIGURING,
            Self::Other(name) => name,
        }
    }

    /// Whether the host is no longer allocated to the account. Every other
    /// state, scrubbing included, still holds one of the allowed hosts.
    #[must_use]
    pub fn is_released(&self) -> bool {
        matches!(self, Self::Released | Self::ReleasedPermanentFailure)
    }
}

/// What the provider needs of one host from `DescribeHosts`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Host {
    /// Host ID, such as `h-012a3456b7890cdef`.
    pub host_id: String,
    /// Its state.
    pub state: HostState,
    /// Zone name; empty if EC2 left it out.
    pub zone_name: String,
    /// The instance type it takes; empty for a whole-family host.
    pub instance_type: String,
    /// The instances on it; at most one for a Mac.
    pub instance_ids: Vec<String>,
    /// When it was allocated: its 24 hours count from here.
    pub allocation_time: Option<Timestamp>,
    /// The host's tags.
    pub tags: BTreeMap<String, String>,
}

impl Host {
    /// Whether an instance can go on it now: `available` and empty. Whether
    /// it is **ours**, or promised to another machine, is the caller's to
    /// know.
    #[must_use]
    pub fn is_vacant(&self) -> bool {
        self.state == HostState::Available && self.instance_ids.is_empty()
    }

    /// When AWS first allows its release, [`MAC_HOST_MIN_ALLOCATION`] after
    /// its allocation; `None` when EC2 did not say when that was.
    #[must_use]
    pub fn releasable_at(&self) -> Option<Timestamp> {
        self.allocation_time?
            .checked_add(MAC_HOST_MIN_ALLOCATION)
            .ok()
    }
}

/// What an `AllocateHosts` needs: one host of one type in one zone. The
/// fixed settings (module docs) are not here: [`Self::to_request`] always
/// adds them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllocateHostRequest {
    /// The instance type, such as [`MAC2_M2_METAL`].
    pub instance_type: String,
    /// The zone **name** in this account, such as `ca-central-1a`.
    pub zone_name: String,
    /// The idempotency token, from [`allocation_token_for`].
    pub client_token: String,
    /// Tags on the host, already validated; `banlieue-provider` required.
    pub tags: BTreeMap<String, String>,
}

impl AllocateHostRequest {
    /// The `AllocateHosts` call.
    ///
    /// # Errors
    /// [`Error::Invalid`] for an empty field, a token EC2 would refuse, or
    /// tags without a `banlieue-provider` value.
    pub fn to_request(&self) -> Result<Ec2Request> {
        require("instance type", &self.instance_type)?;
        require("zone name", &self.zone_name)?;
        require("client token", &self.client_token)?;
        validate_client_token(&self.client_token)?;
        if self.tags.get(TAG_PROVIDER).is_none_or(String::is_empty) {
            return Err(Error::Invalid(format!(
                "a host needs the {TAG_PROVIDER} tag; without it nothing could find or release it"
            )));
        }
        let mut call = Ec2Request::new(ACTION_ALLOCATE_HOSTS)
            .with("InstanceType", &self.instance_type)
            .with("AvailabilityZone", &self.zone_name)
            .with("Quantity", HOST_QUANTITY)
            .with("AutoPlacement", OFF)
            .with("HostRecovery", OFF)
            .with("HostMaintenance", OFF)
            .with("ClientToken", &self.client_token);
        call.params.extend(tag_specification_params(
            1,
            TagResourceType::DedicatedHost,
            &self.tags,
        ));
        Ok(call)
    }
}

/// The `ClientToken` for allocation number `attempt` made for the machine
/// with `uid` in `zone_name`. A retry after a lost response repeats the
/// attempt and gets the same host; a later allocation for the same machine
/// is a new attempt, or it could be answered with a host released long ago
/// (ADR-0196 Decision 3).
#[must_use]
pub fn allocation_token_for(uid: &str, zone_name: &str, attempt: u32) -> String {
    hashed_token(&[
        ALLOCATION_TOKEN_DOMAIN,
        uid,
        zone_name,
        &attempt.to_string(),
    ])
}

/// Whether `host_id` is `h-` and 8 or 17 lowercase hex digits.
#[must_use]
pub fn is_host_id(host_id: &str) -> bool {
    is_resource_id(HOST_ID_PREFIX, host_id)
}

/// The Service Quotas code that limits hosts of `instance_type`; `None` for
/// a type banlieue allocates no host for.
#[must_use]
pub fn host_quota_code(instance_type: &str) -> Option<&'static str> {
    (instance_type == MAC2_M2_METAL).then_some(QUOTA_MAC2_M2_HOSTS)
}

pub(crate) fn require_host_id(host_id: &str) -> Result<()> {
    if is_host_id(host_id) {
        return Ok(());
    }
    Err(Error::Invalid(format!(
        "{host_id:?} is not a host ID (h- and 8 or 17 hex digits)"
    )))
}

/// `DescribeHosts` for every host carrying a tag named `key`, whatever its
/// value (module docs).
///
/// # Errors
/// [`Error::Invalid`] when `key` is empty.
pub fn describe_hosts_by_tag_key(key: &str) -> Result<Ec2Request> {
    require("tag key", key)?;
    Ok(Ec2Request::new(ACTION_DESCRIBE_HOSTS)
        .with("Filter.1.Name", FILTER_TAG_KEY)
        .with("Filter.1.Value.1", key))
}

/// `ReleaseHosts` for one host. Read the answer with
/// [`parse_release_hosts`]; HTTP 200 is not success.
///
/// # Errors
/// [`Error::Invalid`] when `host_id` is not a host ID.
pub fn release_host(host_id: &str) -> Result<Ec2Request> {
    require_host_id(host_id)?;
    Ok(Ec2Request::new(ACTION_RELEASE_HOSTS).with("HostId.1", host_id))
}

/// `ModifyInstancePlacement` pinning a **stopped** instance to `host_id`, so
/// its next start goes there and nowhere else (ADR-0196 Decision 6).
///
/// # Errors
/// [`Error::Invalid`] for an empty instance ID or an ID that is not a host's.
pub fn modify_instance_host(instance_id: &str, host_id: &str) -> Result<Ec2Request> {
    require("instance ID", instance_id)?;
    require_host_id(host_id)?;
    Ok(Ec2Request::new(ACTION_MODIFY_INSTANCE_PLACEMENT)
        .with(P_INSTANCE_ID, instance_id)
        .with("HostId", host_id)
        .with("Tenancy", PLACEMENT_HOST)
        .with("Affinity", PLACEMENT_HOST))
}

#[derive(Deserialize)]
struct RawAllocated {
    #[serde(rename = "hostIdSet", default)]
    host_id_set: Items<String>,
}

/// The host ID of an `AllocateHosts` response.
///
/// # Errors
/// [`Error::Decode`] for malformed XML or a response with no host.
pub fn parse_allocate_hosts(body: &str) -> Result<String> {
    let raw: RawAllocated = decode("AllocateHosts", body)?;
    raw.host_id_set
        .item
        .into_iter()
        .find_map(|id| non_empty(Some(id)))
        .ok_or_else(|| Error::Decode("AllocateHosts returned no host".to_string()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawHostInstance {
    #[serde(default)]
    instance_id: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RawHostProperties {
    #[serde(default)]
    instance_type: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawHost {
    #[serde(default)]
    host_id: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    availability_zone: String,
    #[serde(default)]
    host_properties: RawHostProperties,
    #[serde(default)]
    instances: Items<RawHostInstance>,
    #[serde(default)]
    allocation_time: Option<String>,
    #[serde(default)]
    tag_set: Items<RawTag>,
}

impl RawHost {
    fn into_host(self) -> Result<Host> {
        let host_id = non_empty(Some(self.host_id))
            .ok_or_else(|| Error::Decode("a host has no hostId".to_string()))?;
        let allocation_time = non_empty(self.allocation_time)
            .map(|text| {
                text.parse::<Timestamp>().map_err(|e| {
                    Error::Decode(format!("allocationTime {text:?} of {host_id}: {e}"))
                })
            })
            .transpose()?;
        Ok(Host {
            host_id,
            state: HostState::parse(self.state.trim()),
            zone_name: self.availability_zone.trim().to_string(),
            instance_type: self.host_properties.instance_type.trim().to_string(),
            instance_ids: self
                .instances
                .item
                .into_iter()
                .filter_map(|i| non_empty(Some(i.instance_id)))
                .collect(),
            allocation_time,
            tags: self
                .tag_set
                .item
                .into_iter()
                .map(|t| (t.key, t.value))
                .collect(),
        })
    }
}

#[derive(Deserialize)]
struct RawHosts {
    #[serde(rename = "hostSet", default)]
    host_set: Items<RawHost>,
}

/// The hosts of a `DescribeHosts` response, recently released ones included.
///
/// # Errors
/// [`Error::Decode`] for malformed XML, a host with no ID, or an allocation
/// time that is not RFC 3339.
pub fn parse_describe_hosts(body: &str) -> Result<Vec<Host>> {
    let raw: RawHosts = decode("DescribeHosts", body)?;
    raw.host_set
        .item
        .into_iter()
        .map(RawHost::into_host)
        .collect()
}

#[derive(Deserialize, Default)]
struct RawItemError {
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawUnsuccessful {
    #[serde(default)]
    error: RawItemError,
    #[serde(default)]
    resource_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawReleased {
    #[serde(default)]
    successful: Items<String>,
    #[serde(default)]
    unsuccessful: Items<RawUnsuccessful>,
    #[serde(default)]
    request_id: String,
}

/// Whether a `ReleaseHosts` response released `host_id`.
///
/// # Errors
/// The host's own failure, classified as a 400 would be: an occupied host is
/// [`Error::Conflict`], and a code banlieue does not know (AWS does not
/// document the one for a host under 24 hours old) is
/// [`Error::InvalidRequest`]. [`Error::Decode`] for malformed XML, or an
/// answer that names the host in neither list, which is never read as
/// success.
pub fn parse_release_hosts(body: &str, host_id: &str) -> Result<()> {
    let raw: RawReleased = decode("ReleaseHosts", body)?;
    let failed = raw
        .unsuccessful
        .item
        .into_iter()
        .find(|u| u.resource_id.trim() == host_id);
    if let Some(failed) = failed {
        return Err(classify(AwsFault::new(
            HTTP_BAD_REQUEST,
            failed.error.code.trim(),
            failed.error.message.trim(),
            raw.request_id.trim(),
        )));
    }
    if raw.successful.item.iter().any(|id| id.trim() == host_id) {
        return Ok(());
    }
    Err(Error::Decode(format!(
        "ReleaseHosts did not say whether {host_id} was released"
    )))
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod host_tests;
