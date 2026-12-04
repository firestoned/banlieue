// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Which device a machine gets, decided on the host (ADR-0136 Decision 8).
//!
//! The record of who holds a device is `status.devices` across every machine
//! this host serves, in every namespace; the group node's owner is the
//! second, host-side check (Decision 5). [`assign`] is a pure function of
//! both, the Provider's class mappings and the host's checked devices: the
//! reconciler calls it under one lock per host and writes the result to
//! status before anything is granted, so two reconciles never pick the same
//! device. Cluster API machines, which no scheduler places, are bound by the
//! same rules.

use crate::vfio::{ClassReport, GroupNode, SYS_PCI_DEVICES};
use banlieue_api::banlieue::DeviceClassMapping;
use banlieue_api::infrastructure::{ChDeviceSpec, ChDeviceStatus};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// Condition type: `True` once root's grant succeeded (ADR-0136 Decision 4).
pub const DEVICES_ASSIGNED: &str = "DevicesAssigned";
/// Granted: the VMM may open the device.
pub const REASON_DEVICE_GRANTED: &str = "DeviceGranted";
/// Reserved; the grant has not succeeded yet.
pub const REASON_GRANT_PENDING: &str = "GrantPending";
/// Every device of the class is reserved; the machine waits.
pub const REASON_NO_FREE_DEVICE: &str = "NoFreeDevice";
/// The namespace already holds `maxPerNamespace` of the class; it waits.
pub const REASON_NAMESPACE_DEVICE_LIMIT: &str = "NamespaceDeviceLimit";
/// The host declares no such class.
pub const REASON_UNKNOWN_DEVICE_CLASS: &str = "UnknownDeviceClass";
/// The machine's namespace may not use the class.
pub const REASON_DEVICE_CLASS_NOT_ALLOWED: &str = "DeviceClassNotAllowed";
/// The device fails one of the host checks now.
pub const REASON_DEVICE_NOT_USABLE: &str = "DeviceNotUsable";
/// Root's grant failed; retried.
pub const REASON_GRANT_FAILED: &str = "GrantFailed";

/// One machine this host serves, as far as devices go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holder {
    /// Its namespace.
    pub namespace: String,
    /// Its `metadata.uid`.
    pub machine_uid: String,
    /// Its recorded guest uid, if any.
    pub host_uid: Option<u32>,
    /// Its `status.devices`.
    pub devices: Vec<ChDeviceStatus>,
}

/// The machine asking.
#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    /// Its namespace.
    pub namespace: &'a str,
    /// Its `metadata.uid`.
    pub machine_uid: &'a str,
    /// Its guest uid.
    pub host_uid: u32,
    /// `spec.devices`.
    pub devices: &'a [ChDeviceSpec],
    /// Its current `status.devices`.
    pub reserved: &'a [ChDeviceStatus],
}

/// Who may use which class, from the Provider (ADR-0136 Decision 3).
#[derive(Clone, Copy, Debug)]
pub struct Policy<'a> {
    /// The Provider's home namespace: it may always use its classes.
    pub home: &'a str,
    /// `Provider.spec.capabilities.deviceClasses`.
    pub mappings: &'a [DeviceClassMapping],
    /// The requesting namespace's labels, when this host knows them (the
    /// selector-mode namespace store). Unknown labels match nothing.
    pub namespace_labels: Option<&'a BTreeMap<String, String>>,
}

/// The outcome for one machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Assignment {
    /// What `status.devices` should hold: kept, or newly reserved.
    Reserved(Vec<ChDeviceStatus>),
    /// Nothing now; the reason is retried.
    Wait {
        /// Condition reason.
        reason: &'static str,
        /// Condition message.
        message: String,
    },
    /// Never, as specified.
    Refused {
        /// Condition reason.
        reason: &'static str,
        /// Condition message.
        message: String,
    },
}

/// The sysfs path the VMM attaches a function by.
#[must_use]
pub fn sysfs_path(address: &str) -> PathBuf {
    PathBuf::from(SYS_PCI_DEVICES).join(address)
}

/// Whether `namespace` may use host class `class`.
fn allowed(policy: &Policy<'_>, namespace: &str, class: &str) -> bool {
    if namespace == policy.home {
        return true;
    }
    let Some(labels) = policy.namespace_labels else {
        return false;
    };
    policy
        .mappings
        .iter()
        .filter(|m| m.target.host_class == class)
        .filter_map(|m| m.namespace_selector.as_ref())
        // An empty selector serves nothing, as everywhere in banlieue.
        .any(|sel| !sel.is_empty() && sel.matches(labels))
}

/// The tightest `maxPerNamespace` over the mappings to `class`.
fn limit(policy: &Policy<'_>, class: &str) -> Option<u32> {
    policy
        .mappings
        .iter()
        .filter(|m| m.target.host_class == class)
        .filter_map(|m| m.max_per_namespace)
        .min()
}

/// Decide `request`'s devices (ADR-0136 Decision 8).
#[must_use]
pub fn assign(
    request: &Request<'_>,
    policy: &Policy<'_>,
    reports: &BTreeMap<String, ClassReport>,
    holders: &[Holder],
) -> Assignment {
    let others: Vec<&Holder> = holders
        .iter()
        .filter(|h| h.machine_uid != request.machine_uid)
        .collect();
    let taken: BTreeSet<&str> = others
        .iter()
        .flat_map(|h| h.devices.iter().map(|d| d.address.as_str()))
        .collect();
    let mut out = Vec::new();
    for want in request.devices {
        let class = want.device_class.as_str();
        let Some(report) = reports.get(class) else {
            return Assignment::Refused {
                reason: REASON_UNKNOWN_DEVICE_CLASS,
                message: format!("this host declares no device class {class:?}"),
            };
        };
        if !allowed(policy, request.namespace, class) {
            return Assignment::Refused {
                reason: REASON_DEVICE_CLASS_NOT_ALLOWED,
                message: format!(
                    "namespace {} may not use device class {class:?} on this host (the \
                     Provider's deviceClasses namespaceSelector)",
                    request.namespace
                ),
            };
        }
        // A device this machine can hold: its node free, or already its own.
        let holdable = |d: &&crate::vfio::Device| {
            d.node == GroupNode::Free || d.node == GroupNode::Held(request.host_uid)
        };
        if let Some(kept) = request.reserved.iter().find(|r| r.name == want.name) {
            let still_usable = report
                .usable
                .iter()
                .filter(holdable)
                .any(|d| d.address == kept.address);
            if !still_usable {
                return Assignment::Wait {
                    reason: REASON_DEVICE_NOT_USABLE,
                    message: format!(
                        "reserved device {} cannot be passed through now: {}",
                        kept.address,
                        why(report, &kept.address)
                    ),
                };
            }
            out.push(kept.clone());
            continue;
        }
        if let Some(max) = limit(policy, class) {
            let held = others
                .iter()
                .filter(|h| h.namespace == request.namespace)
                .flat_map(|h| h.devices.iter())
                .filter(|d| d.device_class == class)
                .count();
            if u32::try_from(held).unwrap_or(u32::MAX) >= max {
                return Assignment::Wait {
                    reason: REASON_NAMESPACE_DEVICE_LIMIT,
                    message: format!(
                        "namespace {} already holds {held} of device class {class:?}, its \
                         maxPerNamespace",
                        request.namespace
                    ),
                };
            }
        }
        if report.usable.is_empty() {
            return Assignment::Wait {
                reason: REASON_DEVICE_NOT_USABLE,
                message: format!(
                    "no device of class {class:?} can be passed through now: {}",
                    report.problems.join("; ")
                ),
            };
        }
        let mut free: Vec<_> = report
            .usable
            .iter()
            .filter(|d| !taken.contains(d.address.as_str()))
            .filter(|d| !out.iter().any(|o: &ChDeviceStatus| o.address == d.address))
            .filter(holdable)
            .collect();
        free.sort_by(|a, b| a.address.cmp(&b.address));
        let Some(pick) = free.first() else {
            return Assignment::Wait {
                reason: REASON_NO_FREE_DEVICE,
                message: format!(
                    "every device of class {class:?} on this host is reserved; waiting for one \
                     to be released"
                ),
            };
        };
        out.push(ChDeviceStatus {
            name: want.name.clone(),
            device_class: class.to_string(),
            address: pick.address.clone(),
            iommu_group: pick.group,
        });
    }
    Assignment::Reserved(out)
}

/// The problems that mention `address`, else every problem of the class.
fn why(report: &ClassReport, address: &str) -> String {
    let own: Vec<&str> = report
        .problems
        .iter()
        .filter(|p| p.contains(address))
        .map(String::as_str)
        .collect();
    if own.is_empty() {
        return report.problems.join("; ");
    }
    own.join("; ")
}

/// Guest uids whose grant may be released as orphans: each owns a VFIO
/// group node (`owners`, group to uid, declared or not), no machine this host
/// serves records it, and its VMM is not running (`running_vmms`). The caller
/// must have `holders` from a complete, current list of every machine the
/// host serves, never an unsynced cache.
#[must_use]
pub fn orphans(
    owners: &BTreeMap<u32, u32>,
    holders: &[Holder],
    running_vmms: &BTreeSet<u32>,
) -> Vec<u32> {
    let recorded: BTreeSet<u32> = holders.iter().filter_map(|h| h.host_uid).collect();
    owners
        .values()
        .copied()
        .collect::<BTreeSet<u32>>()
        .into_iter()
        .filter(|uid| !recorded.contains(uid) && !running_vmms.contains(uid))
        .collect()
}

/// What to do about an orphaned grant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OrphanAction {
    /// Its grant unit is active: stopping it runs the release.
    Stop,
    /// Its grant unit is not active, so a stop would release nothing:
    /// grant this declared, usable device again (a no-op on the node the uid
    /// holds), and the next pass stops it.
    Regrant {
        /// The address to name in the request.
        address: String,
    },
    /// Neither: the group is not a declared, usable device's, so only an
    /// administrator can release it.
    Stuck {
        /// Why, and the command that releases it.
        why: String,
    },
}

/// What to do about orphan `uid` (review #5): systemd runs a unit's
/// `ExecStop` only while the unit is active, so a release that failed once
/// is retried by granting again first.
#[must_use]
pub fn orphan_action(
    uid: u32,
    unit_active: bool,
    owners: &BTreeMap<u32, u32>,
    reports: &BTreeMap<String, ClassReport>,
) -> OrphanAction {
    if unit_active {
        return OrphanAction::Stop;
    }
    let groups: BTreeSet<u32> = owners
        .iter()
        .filter(|(_, owner)| **owner == uid)
        .map(|(group, _)| *group)
        .collect();
    let declared = reports
        .values()
        .flat_map(|r| r.usable.iter())
        .find(|d| groups.contains(&d.group));
    if let Some(d) = declared {
        return OrphanAction::Regrant {
            address: d.address.clone(),
        };
    }
    let groups: Vec<String> = groups.iter().map(u32::to_string).collect();
    OrphanAction::Stuck {
        why: format!(
            "guest uid {uid} still owns IOMMU group(s) {} with no machine and no usable declared \
             device to grant again; release it as root: `banlieue host cloud-hypervisor \
             vfio-release --uid {uid}`",
            groups.join(", ")
        ),
    }
}

#[cfg(test)]
#[path = "devices_tests.rs"]
mod devices_tests;
