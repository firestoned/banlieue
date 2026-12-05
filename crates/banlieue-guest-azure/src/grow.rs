// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `banlieue-azure-guest grow`: grow `COS_PERSISTENT` to fill the OS disk,
//! online (ADR-0184 Decision 2).
//!
//! A pre-laid image (ADR-0113) is laid out for `prelay.diskSizeGiB`; the
//! Azure VM's OS disk is usually larger. On an installed boot on Azure
//! (the DMI chassis asset tag, [`azure::is_azure`], and an active or
//! passive Kairos boot) this runs the grow the EC2 helper runs
//! ([`banlieue_guest_disk::grow::grow`]).
//!
//! The disk is never assumed by name. Azure presents the OS disk as SCSI
//! (`sda`) on most sizes and as NVMe (`nvme0n1`) on newer ones, beside a
//! resource disk (often `sdb`) and the provisioning CD-ROM, and the order is
//! not guaranteed. The grow finds the partition by its filesystem label
//! (`/dev/disk/by-label/COS_PERSISTENT`, or the LUKS mapping on it when
//! sealed) and takes its disk from the partition's sysfs parent, so only
//! the disk that holds `COS_PERSISTENT` is ever opened.
//!
//! On a disk the partition already fills (an image that was not pre-laid,
//! or any later boot) nothing is written or run and the command succeeds.

use std::path::PathBuf;

pub use banlieue_guest_disk::grow::{Changes, GrowError};
use banlieue_guest_disk::system::{RealSystem, System};
use banlieue_guest_disk::topology::Paths;

use crate::azure::{self, BootMode};
use crate::kmsg::Logger;

/// What `grow` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Not on Azure: nothing read or written.
    NotAzure,
    /// Not an installed boot (recovery, or no Kairos marker): nothing read
    /// or written.
    NotInstalledBoot(BootMode),
    /// Everything already fills the disk.
    Filled,
    /// Something grew.
    Grew(Changes),
}

/// Where the guest is: the files `grow` reads before acting.
#[derive(Debug, Clone)]
pub struct Host {
    /// DMI `chassis_asset_tag`.
    pub asset_tag: PathBuf,
    /// Kairos's boot-mode marker directory.
    pub mode_dir: PathBuf,
}

impl Host {
    /// The paths on a real guest.
    #[must_use]
    pub fn system() -> Self {
        Self {
            asset_tag: azure::CHASSIS_ASSET_TAG_PATH.into(),
            mode_dir: azure::KAIROS_MODE_DIR.into(),
        }
    }
}

/// The whole `grow` command with every input injected.
///
/// # Errors
/// As [`banlieue_guest_disk::grow::grow`]: no partition labelled
/// `COS_PERSISTENT`, a layout it does not handle, a refused GPT, an I/O
/// error, or `cryptsetup`/`resize2fs` failing.
pub fn run_with(
    host: &Host,
    paths: &Paths,
    sys: &mut dyn System,
    log: &mut Logger,
) -> Result<Outcome, GrowError> {
    if !azure::is_azure(&host.asset_tag) {
        return Ok(Outcome::NotAzure);
    }
    let mode = azure::boot_mode(&host.mode_dir);
    if !mode.is_installed() {
        log.info(&format!("grow: {mode:?} boot, nothing to do"));
        return Ok(Outcome::NotInstalledBoot(mode));
    }
    let changes = banlieue_guest_disk::grow::grow(paths, sys, log)?;
    if !changes.any() {
        log.info("grow: the persistent partition already fills the disk");
        return Ok(Outcome::Filled);
    }
    Ok(Outcome::Grew(changes))
}

/// The `grow` command on a real guest.
///
/// # Errors
/// As [`run_with`].
pub fn run(log: &mut Logger) -> Result<Outcome, GrowError> {
    run_with(&Host::system(), &Paths::system(), &mut RealSystem, log)
}

#[cfg(test)]
#[path = "grow_tests.rs"]
mod grow_tests;
