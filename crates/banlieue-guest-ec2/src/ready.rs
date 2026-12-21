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
//!
//! **An enclave machine** (`/oem/.banlieue-enclave-request` exists,
//! ADR-0187 Decision 5, ADR-0197 Decision 2) reports only once its enclave
//! is in place on this boot ([`crate::markers`]): with `imageSha256`, once
//! `enclave-run` echoed the heartbeat (`enclave-running` holds this boot's
//! ID); without it, once `enclave` carved (`enclave-carved`). It waits for
//! that, bounded by the heartbeat timeout plus [`ENCLAVE_WAIT_MARGIN_SECS`],
//! saying on the console what it waits for, and never reports when either
//! step refused (`enclave-refused`), the enclave already stopped on this
//! boot (`enclave-stopped`), or the request is malformed.

use std::path::{Path, PathBuf};
use std::time::Duration;

use thiserror::Error;

use crate::clock::{Clock, SystemClock};
use crate::ec2::{self, Gate, Host};
use crate::kmsg::{Level, Logger};
use crate::launch::{BYTES_PER_MIB, EIF_PATH, boot_timeout};
use crate::markers::Markers;
use crate::request::{EnclaveRequest, RequestError, read_request};
use crate::state::State;
use crate::userdata::OEM_DIR;

/// The ready record's level: an error-level record reaches a quiet console.
pub const READY_LEVEL: Level = Level::Error;

/// What follows the `banlieue-ec2-guest: ` prefix, before the instance ID.
pub const READY_TEXT: &str = "GuestReady instance=";

/// Beyond the heartbeat timeout, how long `ready` waits for the enclave:
/// the carve, the EIF's copy and the service starts.
pub const ENCLAVE_WAIT_MARGIN_SECS: u64 = 120;

/// Between two looks at the enclave markers.
pub const ENCLAVE_POLL_SECS: u64 = 1;

/// Why `ready` did not report.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ReadyError {
    /// The kernel's boot ID could not be read.
    #[error("no boot ID")]
    NoBootId,
    /// `userdata` did not complete on this boot.
    #[error("user data was not applied on this boot; not reporting ready")]
    UserDataNotApplied,
    /// The enclave request file is malformed.
    #[error("{0}; not reporting ready")]
    EnclaveRequest(RequestError),
    /// `enclave` or `enclave-run` refused on this boot.
    #[error("the enclave was refused on this boot (reason={0}); not reporting ready")]
    EnclaveRefused(String),
    /// The enclave already ran and stopped on this boot.
    #[error("the enclave stopped on this boot (reason={0}); not reporting ready")]
    EnclaveStopped(String),
    /// The enclave's heartbeat was not echoed in time.
    #[error("the enclave was not running after {0:?}; not reporting ready")]
    EnclaveNotRunning(Duration),
    /// The carve did not complete in time.
    #[error("the enclave's CPUs and memory were not carved after {0:?}; not reporting ready")]
    EnclaveNotCarved(Duration),
}

/// Where `ready` looks for the enclave, and how it waits.
pub struct EnclaveWait<'a> {
    /// The run-time markers.
    pub markers: &'a Markers,
    /// The EIF, whose size sets the heartbeat timeout.
    pub eif: PathBuf,
    /// The clock.
    pub clock: &'a mut dyn Clock,
    /// Between two looks.
    pub poll: Duration,
}

/// How long `ready` waits for `req`'s enclave: the heartbeat timeout for
/// its EIF and memory, plus [`ENCLAVE_WAIT_MARGIN_SECS`].
#[must_use]
pub fn enclave_wait_bound(req: &EnclaveRequest, eif_bytes: u64) -> Duration {
    boot_timeout(eif_bytes, u64::from(req.memory_mib) * BYTES_PER_MIB)
        + Duration::from_secs(ENCLAVE_WAIT_MARGIN_SECS)
}

/// Wait, bounded, until `req`'s enclave is in place on boot `boot_id`.
///
/// # Errors
/// [`ReadyError::EnclaveRefused`], [`ReadyError::EnclaveStopped`],
/// [`ReadyError::EnclaveNotRunning`],
/// [`ReadyError::EnclaveNotCarved`].
pub fn wait_for_enclave(
    req: &EnclaveRequest,
    boot_id: &str,
    wait: &mut EnclaveWait<'_>,
    log: &mut Logger,
) -> Result<(), ReadyError> {
    let starts = req.image_sha256.is_some();
    let eif_bytes = if starts {
        std::fs::metadata(&wait.eif).map_or(0, |m| m.len())
    } else {
        0
    };
    let bound = enclave_wait_bound(req, eif_bytes);
    let mut logged = false;
    loop {
        if let Some(reason) = wait.markers.refused() {
            return Err(ReadyError::EnclaveRefused(reason));
        }
        if let Some(reason) = wait.markers.stopped_on(boot_id) {
            return Err(ReadyError::EnclaveStopped(reason));
        }
        let done = if starts {
            wait.markers.running_on(boot_id)
        } else {
            wait.markers.carved_on(boot_id)
        };
        if done {
            return Ok(());
        }
        if wait.clock.elapsed() + wait.poll > bound {
            if starts {
                return Err(ReadyError::EnclaveNotRunning(bound));
            }
            return Err(ReadyError::EnclaveNotCarved(bound));
        }
        if !logged {
            let what = if starts {
                "the enclave's heartbeat"
            } else {
                "the enclave's CPUs and memory to be carved"
            };
            log.log(
                READY_LEVEL,
                &format!("ready: waiting up to {bound:?} for {what}"),
            );
            logged = true;
        }
        wait.clock.sleep(wait.poll);
    }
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
pub fn run_with(
    host: &Host,
    oem_dir: &Path,
    enclave: &mut EnclaveWait<'_>,
    log: &mut Logger,
) -> Result<Outcome, ReadyError> {
    let g = ec2::gate(host);
    if g != Gate::Act {
        log.info(&format!("ready: {g:?}, not reporting"));
        return Ok(Outcome::Skipped(g));
    }
    let boot_id = ec2::boot_id(&host.boot_id).ok_or(ReadyError::NoBootId)?;
    let state = State::read(oem_dir)
        .filter(|s| s.boot_id == boot_id)
        .ok_or(ReadyError::UserDataNotApplied)?;
    if let Some(req) = read_request(oem_dir).map_err(ReadyError::EnclaveRequest)? {
        wait_for_enclave(&req, &boot_id, enclave, log)?;
    }
    log.log(READY_LEVEL, &ready_message(&state.instance_id));
    Ok(Outcome::Reported(state.instance_id))
}

/// The `ready` command on a real guest.
///
/// # Errors
/// As [`run_with`].
pub fn run(log: &mut Logger) -> Result<Outcome, ReadyError> {
    let markers = Markers::system();
    let mut enclave = EnclaveWait {
        markers: &markers,
        eif: PathBuf::from(EIF_PATH),
        clock: &mut SystemClock::default(),
        poll: Duration::from_secs(ENCLAVE_POLL_SECS),
    };
    run_with(&Host::system(), Path::new(OEM_DIR), &mut enclave, log)
}

#[cfg(test)]
#[path = "ready_tests.rs"]
mod ready_tests;
