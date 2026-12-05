// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `banlieue-ec2-guest grow`: grow `COS_PERSISTENT` to fill the volume,
//! online (ADR-0175 Decisions 2 and 5, finding 5).
//!
//! The published template is small; the `EC2Machine`'s volume is sized by
//! its storage class. On an installed boot on EC2 ([`ec2::gate`]) this runs
//! the shared grow ([`banlieue_guest_disk::grow::grow`], ADR-0184 Decision
//! 2): find the partition by label and its disk from the sysfs parent
//! (`nvme0n1` on Nitro, whatever it is called), extend the GPT, tell the
//! kernel, resize the LUKS mapping when sealed, then the ext4 filesystem.
//! Each step decides from the disk, so a restart is a no-op.

pub use banlieue_guest_disk::grow::{CRYPTSETUP, Changes, GrowError, RESIZE2FS};
use banlieue_guest_disk::system::{RealSystem, System};
use banlieue_guest_disk::topology::Paths;

use crate::ec2::{self, Gate, Host};
use crate::kmsg::Logger;

/// What `grow` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Not on EC2, or not an installed boot: nothing read or written.
    Skipped(Gate),
    /// Everything already fills the volume.
    Filled,
    /// Something grew.
    Grew(Changes),
}

/// The whole `grow` command with every input injected.
///
/// # Errors
/// As [`banlieue_guest_disk::grow::grow`].
pub fn run_with(
    host: &Host,
    paths: &Paths,
    sys: &mut dyn System,
    log: &mut Logger,
) -> Result<Outcome, GrowError> {
    let g = ec2::gate(host);
    if g != Gate::Act {
        log.info(&format!("grow: {g:?}, nothing to do"));
        return Ok(Outcome::Skipped(g));
    }
    let changes = banlieue_guest_disk::grow::grow(paths, sys, log)?;
    if !changes.any() {
        log.info("grow: the persistent partition already fills the volume");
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
