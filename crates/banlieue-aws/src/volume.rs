// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! EBS volumes: the leftover check after a terminate (ADR-0174 Decision 3,
//! ADR-0158 Decision 6).
//!
//! `RunInstances` tags the root volume with the machine's ownership tags in
//! the same call and marks it `DeleteOnTermination`, so a terminated
//! instance normally takes its volume with it. The machine finalizer still
//! looks for volumes carrying the machine's `banlieue-owner-uid` once the
//! instance is gone, and deletes any that is `available`, so nothing banlieue
//! created outlives the machine.
//!
//! - [`describe_volumes_by_tag`]: `DescribeVolumes` filtered by one tag.
//! - [`delete_volume`]: `DeleteVolume` for one `vol-<hex>` ID, refused before
//!   sending for anything else.
//! - [`parse_describe_volumes`]: ID, state, zone, attachments and tags.
//!
//! Every query and element name was checked against the EC2 API reference
//! (`DescribeVolumes`, `DeleteVolume`, `Volume`, `VolumeAttachment`).

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::error::{Error, Result};
use crate::instance::{Ec2Request, require};
use crate::tags::tag_filter_name;
use crate::types::{Items, RawTag, decode};

/// `DescribeVolumes`.
pub const ACTION_DESCRIBE_VOLUMES: &str = "DescribeVolumes";
/// `DeleteVolume`.
pub const ACTION_DELETE_VOLUME: &str = "DeleteVolume";

/// A volume ID's prefix.
const VOLUME_ID_PREFIX: &str = "vol-";
/// The hex digits of a short and a long EC2 resource ID.
const VOLUME_ID_HEX_LENS: [usize; 2] = [8, 17];
const P_VOLUME_ID: &str = "VolumeId";
const P_FILTER_1_NAME: &str = "Filter.1.Name";
const P_FILTER_1_VALUE_1: &str = "Filter.1.Value.1";

const STATE_CREATING: &str = "creating";
const STATE_AVAILABLE: &str = "available";
const STATE_IN_USE: &str = "in-use";
const STATE_DELETING: &str = "deleting";
const STATE_DELETED: &str = "deleted";
const STATE_ERROR: &str = "error";

/// A volume's state (`status` in `DescribeVolumes`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VolumeState {
    /// `creating`.
    Creating,
    /// `available`: attached to nothing, and the only state `DeleteVolume`
    /// accepts besides `error`.
    Available,
    /// `in-use`: attached to an instance.
    InUse,
    /// `deleting`: on its way out.
    Deleting,
    /// `deleted`.
    Deleted,
    /// `error`: EC2 lost it; it can still be deleted.
    Error,
    /// A name EC2 does not document (yet), kept as given.
    Other(String),
}

impl VolumeState {
    /// The state for EC2's name.
    #[must_use]
    pub fn parse(name: &str) -> Self {
        match name {
            STATE_CREATING => Self::Creating,
            STATE_AVAILABLE => Self::Available,
            STATE_IN_USE => Self::InUse,
            STATE_DELETING => Self::Deleting,
            STATE_DELETED => Self::Deleted,
            STATE_ERROR => Self::Error,
            other => Self::Other(other.to_string()),
        }
    }

    /// EC2's name for the state.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Creating => STATE_CREATING,
            Self::Available => STATE_AVAILABLE,
            Self::InUse => STATE_IN_USE,
            Self::Deleting => STATE_DELETING,
            Self::Deleted => STATE_DELETED,
            Self::Error => STATE_ERROR,
            Self::Other(name) => name,
        }
    }

    /// Whether `DeleteVolume` accepts a volume in this state: `available`
    /// or `error`. Anything attached, being created or already going is
    /// waited on instead.
    #[must_use]
    pub fn is_deletable(&self) -> bool {
        matches!(self, Self::Available | Self::Error)
    }

    /// Whether the volume is gone or going: `deleting` or `deleted`.
    #[must_use]
    pub fn is_gone(&self) -> bool {
        matches!(self, Self::Deleting | Self::Deleted)
    }
}

/// One attachment of a volume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeAttachment {
    /// The instance it is attached to.
    pub instance_id: String,
    /// The attachment's state (`attaching`, `attached`, `detaching`, ...).
    pub state: String,
    /// Whether the volume goes with the instance.
    pub delete_on_termination: bool,
}

/// What the provider needs of one volume from `DescribeVolumes`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volume {
    /// Volume ID, such as `vol-1234567890abcdef0`.
    pub volume_id: String,
    /// Lifecycle state.
    pub state: VolumeState,
    /// Zone name; empty if EC2 left it out.
    pub zone_name: String,
    /// Its attachments; empty when `available`.
    pub attachments: Vec<VolumeAttachment>,
    /// The volume's tags.
    pub tags: BTreeMap<String, String>,
}

/// A volume as a tagged resource, for a live run's check of what an
/// earlier run left (ADR-0158 Decision 8): one `deleting` or `deleted` is
/// already going away. EC2's `createTime` is not read, so the orphan sweep
/// (which never judges a resource without one) never judges a volume.
impl banlieue_cloud::sweep::Tagged for Volume {
    fn tags(&self) -> &BTreeMap<String, String> {
        &self.tags
    }

    fn created(&self) -> Option<jiff::Timestamp> {
        None
    }

    fn is_gone(&self) -> bool {
        self.state.is_gone()
    }
}

/// Whether `volume_id` is `vol-` and 8 or 17 lowercase hex digits, the
/// shape EC2 issues.
#[must_use]
pub fn is_volume_id(volume_id: &str) -> bool {
    volume_id.strip_prefix(VOLUME_ID_PREFIX).is_some_and(|hex| {
        VOLUME_ID_HEX_LENS.contains(&hex.len())
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// `DescribeVolumes` for the volumes carrying tag `key` with `value`
/// (`Filter.1.Name=tag:<key>`), such as the ownership tag.
///
/// # Errors
/// [`Error::Invalid`] when `key` or `value` is empty: an empty value would
/// match nothing useful, and a missing filter would list every volume.
pub fn describe_volumes_by_tag(key: &str, value: &str) -> Result<Ec2Request> {
    require("tag key", key)?;
    require("tag value", value)?;
    Ok(Ec2Request::new(ACTION_DESCRIBE_VOLUMES)
        .with(P_FILTER_1_NAME, tag_filter_name(key))
        .with(P_FILTER_1_VALUE_1, value))
}

/// `DeleteVolume` for one volume.
///
/// # Errors
/// [`Error::Invalid`] when `volume_id` is not a volume ID, before anything
/// is sent.
pub fn delete_volume(volume_id: &str) -> Result<Ec2Request> {
    if !is_volume_id(volume_id) {
        return Err(Error::Invalid(format!(
            "{volume_id:?} is not a volume ID (vol- and 8 or 17 hex digits)"
        )));
    }
    Ok(Ec2Request::new(ACTION_DELETE_VOLUME).with(P_VOLUME_ID, volume_id))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawAttachment {
    #[serde(default)]
    instance_id: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    delete_on_termination: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawVolume {
    #[serde(default)]
    volume_id: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    availability_zone: String,
    #[serde(default)]
    attachment_set: Items<RawAttachment>,
    #[serde(default)]
    tag_set: Items<RawTag>,
}

#[derive(Deserialize)]
struct RawVolumes {
    #[serde(rename = "volumeSet", default)]
    volume_set: Items<RawVolume>,
}

/// The volumes of a `DescribeVolumes` response.
///
/// # Errors
/// [`Error::Decode`] for malformed XML or a volume with no ID.
pub fn parse_describe_volumes(body: &str) -> Result<Vec<Volume>> {
    let raw: RawVolumes = decode("DescribeVolumes", body)?;
    raw.volume_set
        .item
        .into_iter()
        .map(|v| {
            let volume_id = v.volume_id.trim().to_string();
            if volume_id.is_empty() {
                return Err(Error::Decode("a volume has no volumeId".to_string()));
            }
            Ok(Volume {
                volume_id,
                state: VolumeState::parse(v.status.trim()),
                zone_name: v.availability_zone.trim().to_string(),
                attachments: v
                    .attachment_set
                    .item
                    .into_iter()
                    .map(|a| VolumeAttachment {
                        instance_id: a.instance_id.trim().to_string(),
                        state: a.status.trim().to_string(),
                        delete_on_termination: a.delete_on_termination.unwrap_or(false),
                    })
                    .collect(),
                tags: v
                    .tag_set
                    .item
                    .into_iter()
                    .map(|t| (t.key, t.value))
                    .collect(),
            })
        })
        .collect()
}

#[cfg(test)]
#[path = "volume_tests.rs"]
mod volume_tests;
