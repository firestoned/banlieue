// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The host checks for PCI passthrough (ADR-0136 Decision 2).
//!
//! banlieue does not configure a host for VFIO: the IOMMU on the kernel
//! command line and the `vfio-pci` binding are the admin's, and need a
//! reboot. It checks, and refuses as a hard failure:
//!
//! - no IOMMU, the ACS override, unsafe interrupts, or no VFIO container;
//! - a declared device that does not exist, is not on `vfio-pci`, or has no
//!   reset method;
//! - a group with an endpoint on a host driver (PCI bridges excepted);
//! - a group node that is missing, not a `vfio` character device, or in any
//!   state but root's `0600` (free) or a guest uid's `0600` (held);
//! - two declared devices in one group.
//!
//! The same checks serve `banlieue host cloud-hypervisor install`,
//! preflight and selftest (through the host probe), the provider (which
//! publishes a class's devices and `gpuPassthrough` only when they pass),
//! and the root grant. Everything is read through [`VfioView`], so each
//! check is a pure function over what the host shows, and the address is
//! validated before any path is built from it.

use crate::host_config::GuestsSection;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Where the kernel lists PCI functions, by address.
pub const SYS_PCI_DEVICES: &str = "/sys/bus/pci/devices";
/// One directory per IOMMU group; empty without an IOMMU.
pub const SYS_IOMMU_GROUPS: &str = "/sys/kernel/iommu_groups";
/// The running kernel's command line.
pub const PROC_CMDLINE: &str = "/proc/cmdline";
/// Character and block device majors, by driver name.
pub const PROC_DEVICES: &str = "/proc/devices";
/// VFIO without interrupt remapping (`Y`), when the type-1 IOMMU driver is
/// loaded.
pub const UNSAFE_INTERRUPTS: &str =
    "/sys/module/vfio_iommu_type1/parameters/allow_unsafe_interrupts";
/// The VFIO group nodes' directory.
pub const DEV_VFIO: &str = "/dev/vfio";
/// The VFIO container, a misc device every VMM with a device opens.
pub const VFIO_CONTAINER: &str = "/dev/vfio/vfio";
/// The driver a passed-through function must be bound to.
pub const VFIO_PCI_DRIVER: &str = "vfio-pci";
/// The group nodes' major's name in `/proc/devices`.
const VFIO_MAJOR_NAME: &str = "vfio";
/// The kernel parameter that splits groups the hardware does not isolate.
const ACS_OVERRIDE: &str = "pcie_acs_override";
/// PCI class of a PCI-to-PCI bridge (`0x0604xx`).
const PCI_CLASS_BRIDGE_PREFIX: &str = "0x0604";
/// Permission bits a group node may have.
const NODE_MODE: u32 = 0o600;
/// Group and other permission bits.
const GROUP_OTHER_BITS: u32 = 0o077;
/// Permission bits of a mode.
const PERMISSION_BITS: u32 = 0o7777;
/// Hex digits in a PCI domain.
const DOMAIN_DIGITS: usize = 4;
/// Hex digits in a bus or device number.
const BUS_DIGITS: usize = 2;
/// Highest PCI device number.
const MAX_PCI_DEVICE: u32 = 0x1f;
/// Highest PCI function number.
const MAX_PCI_FUNCTION: u32 = 7;
/// Hexadecimal.
const HEX_RADIX: u32 = 16;
/// The `0x` before a sysfs hex id.
const HEX_PREFIX: &str = "0x";

/// What a device node is, without following a link to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeInfo {
    /// The major number when it is a character device; `None` otherwise.
    pub char_major: Option<u32>,
    /// Owning uid.
    pub uid: u32,
    /// Owning gid.
    pub gid: u32,
    /// Permission bits.
    pub mode: u32,
}

/// What the checks read from the host. Every method answers `None` for a
/// path that is absent or unreadable; none of them follows a link at the
/// final component except [`Self::read_to_string`] and [`Self::list`],
/// which read sysfs attributes and directories.
pub trait VfioView {
    /// Where a symlink points.
    fn read_link(&self, path: &Path) -> Option<PathBuf>;
    /// A small text file.
    fn read_to_string(&self, path: &Path) -> Option<String>;
    /// A directory's entry names.
    fn list(&self, path: &Path) -> Option<Vec<String>>;
    /// A device node, not following a symlink there.
    fn node(&self, path: &Path) -> Option<NodeInfo>;
}

/// The host itself, read through `std::fs`.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealView;

impl VfioView for RealView {
    fn read_link(&self, path: &Path) -> Option<PathBuf> {
        std::fs::read_link(path).ok()
    }
    fn read_to_string(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }
    fn list(&self, path: &Path) -> Option<Vec<String>> {
        let entries = std::fs::read_dir(path).ok()?;
        Some(
            entries
                .filter_map(|e| e.ok()?.file_name().into_string().ok())
                .collect(),
        )
    }
    fn node(&self, path: &Path) -> Option<NodeInfo> {
        real_node(path)
    }
}

/// [`NodeInfo`] for `path` on this host, without following a symlink.
#[must_use]
pub fn real_node(path: &Path) -> Option<NodeInfo> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let m = std::fs::symlink_metadata(path).ok()?;
    let char_major = m
        .file_type()
        .is_char_device()
        .then(|| rustix::fs::major(m.rdev()));
    Some(NodeInfo {
        char_major,
        uid: m.uid(),
        gid: m.gid(),
        mode: m.mode() & PERMISSION_BITS,
    })
}

/// Who holds a group node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupNode {
    /// `root:root`, no group or other bits: no guest holds it.
    Free,
    /// `<uid>:<uid> 0600`, `uid` in the guest range: that guest holds it.
    Held(u32),
}

/// A declared device that passes every check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// Its PCI address.
    pub address: String,
    /// Its IOMMU group.
    pub group: u32,
    /// `vendor:device`, as `lspci -n` prints it, when sysfs shows both.
    pub vendor_device: Option<String>,
    /// Who holds its group node.
    pub node: GroupNode,
}

/// One host device class, checked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClassReport {
    /// The devices that pass every check, in declared order.
    pub usable: Vec<Device>,
    /// Why the others, or the host, do not.
    pub problems: Vec<String>,
}

/// Whether `s` is a PCI address as sysfs names it: `DDDD:BB:DD.F`, lowercase
/// hex, device at most `1f`, function at most `7`.
#[must_use]
pub fn valid_address(s: &str) -> bool {
    let hex = |part: &str, digits: usize| {
        part.len() == digits
            && part
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    let Some((domain, rest)) = s.split_once(':') else {
        return false;
    };
    let Some((bus, rest)) = rest.split_once(':') else {
        return false;
    };
    let Some((device, function)) = rest.split_once('.') else {
        return false;
    };
    if !(hex(domain, DOMAIN_DIGITS) && hex(bus, BUS_DIGITS) && hex(device, BUS_DIGITS)) {
        return false;
    }
    let device_ok = u32::from_str_radix(device, HEX_RADIX).is_ok_and(|d| d <= MAX_PCI_DEVICE);
    let function_ok =
        function.len() == 1 && function.parse::<u32>().is_ok_and(|f| f <= MAX_PCI_FUNCTION);
    device_ok && function_ok
}

/// Problems that make every device on this host unusable.
#[must_use]
pub fn host_problems(view: &dyn VfioView) -> Vec<String> {
    let mut bad = Vec::new();
    if view
        .list(Path::new(SYS_IOMMU_GROUPS))
        .is_none_or(|g| g.is_empty())
    {
        bad.push(format!(
            "no IOMMU: {SYS_IOMMU_GROUPS} is empty (intel_iommu=on or amd_iommu=on on the kernel \
             command line, and VT-d/AMD-Vi in firmware)"
        ));
    }
    let cmdline = view
        .read_to_string(Path::new(PROC_CMDLINE))
        .unwrap_or_default();
    if cmdline
        .split_whitespace()
        .any(|w| w.split('=').next() == Some(ACS_OVERRIDE))
    {
        bad.push(format!(
            "{ACS_OVERRIDE} is on the kernel command line: it splits IOMMU groups the hardware \
             does not isolate, so a group would no longer confine a device's DMA"
        ));
    }
    if view
        .read_to_string(Path::new(UNSAFE_INTERRUPTS))
        .is_some_and(|v| matches!(v.trim(), "Y" | "1"))
    {
        bad.push(
            "vfio_iommu_type1 allow_unsafe_interrupts is set: VFIO without interrupt remapping \
             lets a device inject interrupts into the host"
                .to_string(),
        );
    }
    if view.node(Path::new(VFIO_CONTAINER)).is_none() {
        bad.push(format!(
            "{VFIO_CONTAINER} is missing (is the vfio module loaded?)"
        ));
    }
    bad
}

/// The name of the last component of a symlink's target.
fn link_name(view: &dyn VfioView, path: &Path) -> Option<String> {
    let target = view.read_link(path)?;
    Some(target.file_name()?.to_string_lossy().into_owned())
}

/// The major `/proc/devices` lists for character driver `name`.
fn char_major(view: &dyn VfioView, name: &str) -> Option<u32> {
    let text = view.read_to_string(Path::new(PROC_DEVICES))?;
    let chars = text.split("Block devices:").next()?;
    chars.lines().find_map(|l| {
        let mut parts = l.split_whitespace();
        let major = parts.next()?.parse().ok()?;
        (parts.next()? == name && parts.next().is_none()).then_some(major)
    })
}

/// `vendor:device` from sysfs's `0x`-prefixed ids.
fn vendor_device(view: &dyn VfioView, dev: &Path) -> Option<String> {
    let id = |f: &str| {
        let text = view.read_to_string(&dev.join(f))?;
        let hex = text.trim().strip_prefix(HEX_PREFIX)?;
        Some(hex.to_ascii_lowercase())
    };
    Some(format!("{}:{}", id("vendor")?, id("device")?))
}

/// The state of a group node, or why it is refused.
fn node_state(
    view: &dyn VfioView,
    group: u32,
    vfio_major: Option<u32>,
    guests: &GuestsSection,
) -> Result<GroupNode, String> {
    let path = PathBuf::from(format!("{DEV_VFIO}/{group}"));
    let Some(n) = view.node(&path) else {
        return Err(format!(
            "{} is missing (is the device bound to vfio-pci?)",
            path.display()
        ));
    };
    if n.char_major.is_none() || n.char_major != vfio_major {
        return Err(format!("{} is not a vfio character device", path.display()));
    }
    if n.uid == 0 && n.gid == 0 && n.mode & GROUP_OTHER_BITS == 0 {
        return Ok(GroupNode::Free);
    }
    if n.uid == n.gid && guests.contains(n.uid) && n.mode == NODE_MODE {
        return Ok(GroupNode::Held(n.uid));
    }
    let owner = if n.uid == 0 {
        "root".to_string()
    } else {
        n.uid.to_string()
    };
    Err(format!(
        "{} is {owner}:{} {:04o}: managed by something else (a udev rule, libvirt); a declared \
         device's group node must be root:root 0600 or a guest's 0600",
        path.display(),
        n.gid,
        n.mode
    ))
}

/// Check one declared device. The host-wide checks are
/// [`host_problems`]'s, not repeated here.
///
/// # Errors
/// Every reason the device cannot be passed through, each naming it.
pub fn check_device(
    view: &dyn VfioView,
    address: &str,
    guests: &GuestsSection,
) -> Result<Device, Vec<String>> {
    if !valid_address(address) {
        return Err(vec![format!(
            "{address:?} is not a PCI address (DDDD:BB:DD.F, lowercase)"
        )]);
    }
    let dev = Path::new(SYS_PCI_DEVICES).join(address);
    if view.read_link(&dev).is_none() {
        return Err(vec![format!("{address}: no such PCI device")]);
    }
    let mut bad = Vec::new();
    match link_name(view, &dev.join("driver")) {
        Some(d) if d == VFIO_PCI_DRIVER => {}
        Some(d) => bad.push(format!("{address}: bound to {d}, not {VFIO_PCI_DRIVER}")),
        None => bad.push(format!("{address}: not bound to {VFIO_PCI_DRIVER}")),
    }
    let has_reset = view
        .read_to_string(&dev.join("reset_method"))
        .is_some_and(|r| !r.trim().is_empty());
    if !has_reset {
        bad.push(format!(
            "{address}: no reset method, so a device used by one guest could not be reset \
             before the next"
        ));
    }
    let Some(group) = link_name(view, &dev.join("iommu_group")).and_then(|g| g.parse::<u32>().ok())
    else {
        bad.push(format!("{address}: in no IOMMU group"));
        return Err(bad);
    };
    let members = view
        .list(
            &Path::new(SYS_IOMMU_GROUPS)
                .join(group.to_string())
                .join("devices"),
        )
        .unwrap_or_default();
    for member in members.iter().filter(|m| m.as_str() != address) {
        let mdev = Path::new(SYS_PCI_DEVICES).join(member);
        let Some(driver) = link_name(view, &mdev.join("driver")) else {
            continue;
        };
        if driver == VFIO_PCI_DRIVER {
            continue;
        }
        let bridge = view
            .read_to_string(&mdev.join("class"))
            .is_some_and(|c| c.trim().starts_with(PCI_CLASS_BRIDGE_PREFIX));
        if !bridge {
            bad.push(format!(
                "{address}: IOMMU group {group} is not viable: {member} is bound to {driver}"
            ));
        }
    }
    let node = node_state(view, group, char_major(view, VFIO_MAJOR_NAME), guests)
        .map_err(|e| format!("{address}: {e}"));
    let node = match node {
        Ok(n) => n,
        Err(e) => {
            bad.push(e);
            return Err(bad);
        }
    };
    if !bad.is_empty() {
        return Err(bad);
    }
    Ok(Device {
        address: address.to_string(),
        group,
        vendor_device: vendor_device(view, &dev),
        node,
    })
}

/// Check every declared class. A host problem leaves every class with
/// nothing usable; two declared devices in one IOMMU group are both
/// refused; otherwise each class keeps the devices that pass.
#[must_use]
pub fn check_classes(
    view: &dyn VfioView,
    classes: &BTreeMap<String, Vec<String>>,
    guests: &GuestsSection,
) -> BTreeMap<String, ClassReport> {
    let host = host_problems(view);
    if !host.is_empty() {
        return classes
            .keys()
            .map(|c| {
                (
                    c.clone(),
                    ClassReport {
                        usable: Vec::new(),
                        problems: host.clone(),
                    },
                )
            })
            .collect();
    }
    // Groups are judged on what is declared, whatever else is wrong with a
    // device: two declared functions in one group are one unit given twice.
    let mut by_group: BTreeMap<u32, Vec<&str>> = BTreeMap::new();
    for address in classes.values().flatten() {
        if let Some(g) = declared_group(view, address) {
            by_group.entry(g).or_default().push(address);
        }
    }
    let mut reports: BTreeMap<String, ClassReport> = BTreeMap::new();
    for (class, addresses) in classes {
        let report = reports.entry(class.clone()).or_default();
        for address in addresses {
            let sharing = declared_group(view, address).and_then(|g| {
                let others: Vec<&str> = by_group
                    .get(&g)?
                    .iter()
                    .copied()
                    .filter(|a| a != address)
                    .collect();
                (!others.is_empty()).then(|| (g, others.join(", ")))
            });
            if let Some((g, others)) = sharing {
                report.problems.push(format!(
                    "{address} and {others} share IOMMU group {g}: a group is assigned whole, so \
                     declare one of them"
                ));
                continue;
            }
            match check_device(view, address, guests) {
                Ok(d) => report.usable.push(d),
                Err(mut e) => report.problems.append(&mut e),
            }
        }
    }
    reports
}

/// The IOMMU group of a well-formed declared address, if sysfs shows one.
fn declared_group(view: &dyn VfioView, address: &str) -> Option<u32> {
    if !valid_address(address) {
        return None;
    }
    let dev = Path::new(SYS_PCI_DEVICES).join(address);
    link_name(view, &dev.join("iommu_group"))?.parse().ok()
}

/// The one key of a grant request.
pub const REQUEST_KEY: &str = "address";
/// The most a grant request may hold. A real one is `address=` and a PCI
/// address; anything longer is refused unread.
pub const MAX_REQUEST_BYTES: usize = 64;

/// The file name of guest `uid`'s grant request under `<state root>/units`.
#[must_use]
pub fn request_file_name(uid: u32) -> String {
    format!("vfio-{uid}.request")
}

/// The request the provider writes for root's grant (ADR-0136 Decision 5).
#[must_use]
pub fn request_body(address: &str) -> String {
    format!("{REQUEST_KEY}={address}\n")
}

/// Parse a grant request: exactly one line, `address=DDDD:BB:DD.F`, with
/// at most a final newline. Root reads this file, so anything else is
/// refused, never interpreted.
///
/// # Errors
/// Why the text is not a request.
pub fn parse_request(text: &str) -> Result<String, String> {
    if text.len() > MAX_REQUEST_BYTES {
        return Err(format!("longer than {MAX_REQUEST_BYTES} bytes"));
    }
    let line = text.strip_suffix('\n').unwrap_or(text);
    let Some(address) = line
        .strip_prefix(REQUEST_KEY)
        .and_then(|rest| rest.strip_prefix('='))
    else {
        return Err(format!("not one {REQUEST_KEY}=<PCI address> line"));
    };
    if !valid_address(address) {
        return Err(format!("{address:?} is not a PCI address"));
    }
    Ok(address.to_string())
}

/// What the grant does to a group node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Grant {
    /// The node is free: make it the uid's.
    Change {
        /// `/dev/vfio/<group>`.
        node: PathBuf,
        /// The IOMMU group.
        group: u32,
    },
    /// The uid already holds it: a restart, nothing to change.
    AlreadyHeld {
        /// `/dev/vfio/<group>`.
        node: PathBuf,
        /// The IOMMU group.
        group: u32,
    },
}

/// Decide root's grant of `address` to guest `uid` (ADR-0136 Decision 5),
/// against root's own `classes` and guest range and the host as it is now.
///
/// # Errors
/// Why the grant is refused: the uid is not a guest's, the address is not
/// declared, the device fails a check now, another guest holds its group,
/// or this uid already holds another group.
pub fn decide_grant(
    view: &dyn VfioView,
    classes: &BTreeMap<String, Vec<String>>,
    guests: &GuestsSection,
    uid: u32,
    address: &str,
) -> Result<Grant, String> {
    if !guests.contains(uid) {
        return Err(format!("{uid} is not a guest uid on this host"));
    }
    if !classes.values().flatten().any(|a| a == address) {
        return Err(format!("{address} is not declared in any device class"));
    }
    let reports = check_classes(view, classes, guests);
    let usable = || reports.values().flat_map(|r| r.usable.iter());
    let Some(device) = usable().find(|d| d.address == address) else {
        let all: Vec<&String> = reports.values().flat_map(|r| r.problems.iter()).collect();
        let own: Vec<&String> = all
            .iter()
            .copied()
            .filter(|p| p.contains(address))
            .collect();
        let why = if own.is_empty() { all } else { own };
        let why: Vec<&str> = why.into_iter().map(String::as_str).collect();
        return Err(format!(
            "{address} cannot be passed through now: {}",
            why.join("; ")
        ));
    };
    // One group per guest, counting every group node the uid owns, declared
    // or not (review #2).
    if let Some(other) = group_nodes(view)
        .into_iter()
        .find(|(g, n)| *g != device.group && n.uid == uid)
        .map(|(g, _)| g)
    {
        return Err(format!(
            "guest uid {uid} already holds IOMMU group {other}; one group per guest"
        ));
    }
    let node = PathBuf::from(format!("{DEV_VFIO}/{}", device.group));
    match device.node {
        GroupNode::Free => Ok(Grant::Change {
            node,
            group: device.group,
        }),
        GroupNode::Held(holder) if holder == uid => Ok(Grant::AlreadyHeld {
            node,
            group: device.group,
        }),
        GroupNode::Held(holder) => Err(format!(
            "{address}: IOMMU group {} is held by guest uid {holder}",
            device.group
        )),
    }
}

/// Every VFIO group node on the host, by group, with what it is: each
/// numeric entry of `/dev/vfio` that is a character device of the VFIO
/// major. Declared or not: who holds a group is a fact about the node, and a
/// device removed from the config does not stop a uid owning its node.
#[must_use]
pub fn group_nodes(view: &dyn VfioView) -> BTreeMap<u32, NodeInfo> {
    let major = vfio_major(view);
    view.list(Path::new(DEV_VFIO))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|name| {
            let group = name.parse::<u32>().ok()?;
            let node = view.node(&Path::new(DEV_VFIO).join(&name))?;
            (node.char_major.is_some() && node.char_major == major).then_some((group, node))
        })
        .collect()
}

/// The guest uids that own any VFIO group node, declared or not: a uid that
/// does is never handed to a new machine, and its machine's release is not
/// done (ADR-0136 Decision 8).
#[must_use]
pub fn group_holders(view: &dyn VfioView, guests: &GuestsSection) -> BTreeSet<u32> {
    group_nodes(view)
        .values()
        .map(|n| n.uid)
        .filter(|uid| guests.contains(*uid))
        .collect()
}

/// The VFIO group nodes `uid` owns, declared or not, for release (ADR-0136
/// Decision 5). Nothing the provider wrote is consulted, and a device that
/// has gone bad, or was removed from the config, is still released.
#[must_use]
pub fn held_nodes(view: &dyn VfioView, uid: u32) -> Vec<PathBuf> {
    group_nodes(view)
        .into_iter()
        .filter(|(_, n)| n.uid == uid)
        .map(|(g, _)| PathBuf::from(format!("{DEV_VFIO}/{g}")))
        .collect()
}

/// The major of VFIO group nodes on this host, from `/proc/devices`.
#[must_use]
pub fn vfio_major(view: &dyn VfioView) -> Option<u32> {
    char_major(view, VFIO_MAJOR_NAME)
}

#[cfg(test)]
#[path = "vfio_tests.rs"]
mod vfio_tests;
