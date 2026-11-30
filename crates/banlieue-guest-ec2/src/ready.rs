// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `banlieue-ec2-guest ready`: tell the provider the guest is ready, through
//! the serial console (ADR-0175 Decisions 5 and 6, finding 3).
//!
//! On an installed boot on EC2, after user data applied, this writes one
//! record to `/dev/kmsg` at **level 3**:
//!
//! ```text
//! banlieue-ec2-guest: GuestReady instance=<instance-id>
//! ```
//!
//! Kairos boots `quiet`, which hides the default level from the console;
//! level 3 still reaches it, and EC2 captures the console for
//! `GetConsoleOutput`. The provider's matcher
//! (`banlieue_aws::console::READY_MARKER`) accepts it only with its own
//! instance's ID; a test in `banlieue-aws` checks this record against it
//! byte for byte.
//!
//! "After user data applied" is two checks: the layer's unit is ordered
//! after `cos-setup-network.service` (every stage of the image and of user
//! data has run), and this command reports only when `userdata` recorded
//! **this** boot ([`crate::state`]); a boot on which user data was refused
//! or could not be fetched never reports. The line is written on every
//! boot: `GuestReady` is sticky, so a later one only confirms.

use std::path::Path;

use thiserror::Error;

use crate::ec2::{self, Gate, Host};
use crate::kmsg::{Level, Logger};
use crate::state::State;
use crate::userdata::OEM_DIR;

/// The ready record's level: an error-level record reaches a quiet console.
pub const READY_LEVEL: Level = Level::Error;

/// What follows the `banlieue-ec2-guest: ` prefix, before the instance ID.
pub const READY_TEXT: &str = "GuestReady instance=";

/// Why `ready` did not report.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ReadyError {
    /// The kernel's boot ID could not be read.
    #[error("no boot ID")]
    NoBootId,
    /// `userdata` did not complete on this boot.
    #[error("user data was not applied on this boot; not reporting ready")]
    UserDataNotApplied,
}

/// What `ready` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Not on EC2, or not an installed boot: nothing written.
    Skipped(Gate),
    /// The ready line was written for this instance.
    Reported(String),
}

/// The ready record's message (the logger adds the prefix and level).
#[must_use]
pub fn ready_message(instance_id: &str) -> String {
    format!("{READY_TEXT}{instance_id}")
}

/// The whole `ready` command with every input injected.
///
/// # Errors
/// [`ReadyError`]; nothing is reported.
pub fn run_with(host: &Host, oem_dir: &Path, log: &mut Logger) -> Result<Outcome, ReadyError> {
    let g = ec2::gate(host);
    if g != Gate::Act {
        log.info(&format!("ready: {g:?}, not reporting"));
        return Ok(Outcome::Skipped(g));
    }
    let boot_id = ec2::boot_id(&host.boot_id).ok_or(ReadyError::NoBootId)?;
    let state = State::read(oem_dir)
        .filter(|s| s.boot_id == boot_id)
        .ok_or(ReadyError::UserDataNotApplied)?;
    log.log(READY_LEVEL, &ready_message(&state.instance_id));
    Ok(Outcome::Reported(state.instance_id))
}

/// The `ready` command on a real guest.
///
/// # Errors
/// As [`run_with`].
pub fn run(log: &mut Logger) -> Result<Outcome, ReadyError> {
    run_with(&Host::system(), Path::new(OEM_DIR), log)
}

#[cfg(test)]
#[path = "ready_tests.rs"]
mod ready_tests;
