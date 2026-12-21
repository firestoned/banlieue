// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `banlieue-ec2-guest userdata`: user data from IMDSv2 into `/oem`
//! (ADR-0175 Decisions 5 and 6, findings 1 and 2).
//!
//! Kairos's datasources do not read EC2's metadata service with a session
//! token, and banlieue requires one (ADR-0174 Decision 3). On an installed
//! boot on EC2 this command, run in the **initramfs** stage so the `boot`,
//! `network` and `network.after` stages of the same boot apply what it
//! writes:
//!
//! 1. waits up to 60 s for a route to IMDS, then takes a token (`PUT`,
//!    TTL 60 s);
//! 2. reads the instance ID, and user data within 16 KiB;
//! 3. accepts user data only as a `#cloud-config` document (UTF-8, no NUL)
//!    and writes it to `/oem/91_ec2_userdata.yaml`, mode 0600, through a
//!    temporary file, `fsync` and `rename`; the same bytes again change
//!    nothing, and anything refused writes nothing;
//! 4. records the instance ID and this boot's ID for `ready`
//!    ([`crate::state`]).
//!
//! **banlieue's envelope** (ADR-0197 Decision 1, point 4): user data that is
//! an outer `multipart/mixed` whose first part has banlieue's enclave
//! request media type ([`crate::envelope`]) is taken apart. The request's
//! body is written verbatim to `/oem/.banlieue-enclave-request`
//! ([`crate::request`]) through the same temporary file, `fsync` and
//! `rename`, **before** the user's part is looked at, so a refused user
//! part never drops the request; the user's part, when there is one, then
//! goes through rules 3 and 4 exactly as a whole document would. A
//! malformed envelope or request writes nothing. Anything that is not
//! banlieue's envelope is handled exactly as before. Later boots, with IMDS
//! off, read the request from `COS_OEM` like the user data.
//!
//! **IMDS turned off** (every boot after the first ready) is not an error:
//! the file already on `COS_OEM` is the copy Kairos applies, so the command
//! confirms it for this boot and succeeds. User data is never logged.

use std::path::{Path, PathBuf};
use std::time::Duration;

use thiserror::Error;

use crate::clock::{Clock, SystemClock};
use crate::ec2::{self, Gate, Host};
use crate::envelope::{EnvelopeError, parse_envelope};
use crate::imds::{self, HttpImds, Imds, ImdsError};
use crate::kmsg::Logger;
use crate::oemfile::write_atomically;
use crate::request::{REQUEST_FILE_NAME, write_request};
use crate::state::State;

/// Kairos's OEM partition, where every `*.yaml` is applied on every boot.
pub const OEM_DIR: &str = "/oem";

/// The file user data is written to. Sorts after the image's own
/// `90_custom.yaml`, so user data layers over the baked configuration.
pub const USER_DATA_FILE_NAME: &str = "91_ec2_userdata.yaml";

/// User data may carry secrets (a join token): owner read/write only.
pub const USER_DATA_FILE_MODE: u32 = 0o600;

/// The temporary file the write goes through: a dot file without a `.yaml`
/// extension, so Kairos never reads it.
const TEMP_FILE_NAME: &str = ".91_ec2_userdata.tmp";

/// EC2's own limit on user data, and the most read.
pub const USER_DATA_MAX_BYTES: usize = 16 * 1024;

/// The header Kairos's collector requires; a file without it is silently
/// skipped, so anything else is refused here instead.
pub const CLOUD_CONFIG_HEADER: &str = "#cloud-config";

/// First wait after IMDS was unreachable.
const INITIAL_BACKOFF_MILLIS: u64 = 250;
/// Longest wait between attempts.
const MAX_BACKOFF_SECS: u64 = 5;
/// How long to wait for a route to IMDS (ADR-0175 Decision 5).
const ROUTE_DEADLINE_SECS: u64 = 60;

/// How long to wait for IMDS to become reachable.
#[derive(Debug, Clone, Copy)]
pub struct WaitPolicy {
    /// First back-off.
    pub initial: Duration,
    /// Back-off ceiling.
    pub max: Duration,
    /// Total time allowed.
    pub deadline: Duration,
}

impl WaitPolicy {
    /// The policy on a real guest.
    #[must_use]
    pub fn system() -> Self {
        Self {
            initial: Duration::from_millis(INITIAL_BACKOFF_MILLIS),
            max: Duration::from_secs(MAX_BACKOFF_SECS),
            deadline: Duration::from_secs(ROUTE_DEADLINE_SECS),
        }
    }
}

/// Why `userdata` failed. Never carries user data itself.
#[derive(Debug, Error)]
pub enum UserDataError {
    /// IMDS could not be used, and there is no earlier copy to fall back on.
    #[error(transparent)]
    Imds(#[from] ImdsError),
    /// User data was refused; nothing was written.
    #[error("user data refused: {0}")]
    Refused(&'static str),
    /// banlieue's envelope was refused; nothing was written.
    #[error("user data refused: {0}")]
    Envelope(#[from] EnvelopeError),
    /// IMDS gave no usable instance ID, and none is recorded.
    #[error("no instance ID")]
    NoInstanceId,
    /// The kernel's boot ID could not be read.
    #[error("no boot ID")]
    NoBootId,
    /// Writing `/oem` failed.
    #[error("writing {path}: {source}")]
    Write {
        /// The file being written.
        path: PathBuf,
        /// The I/O error.
        source: std::io::Error,
    },
}

/// What `userdata` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Not on EC2, or not an installed boot: nothing read or written.
    Skipped(Gate),
    /// User data was written (this many bytes).
    Written(usize),
    /// The file already held exactly this user data.
    Unchanged,
    /// The instance has no user data; nothing written.
    NoUserData,
    /// IMDS is turned off (or unreachable after the first boot): the copy
    /// already on `COS_OEM` stands.
    ImdsOff,
}

/// Check user data: at most [`USER_DATA_MAX_BYTES`], UTF-8 with no NUL,
/// and a first line of exactly [`CLOUD_CONFIG_HEADER`] (trailing
/// whitespace allowed).
///
/// # Errors
/// [`UserDataError::Refused`], naming the rule, never the content.
pub fn validate_user_data(bytes: &[u8]) -> Result<(), UserDataError> {
    if bytes.len() > USER_DATA_MAX_BYTES {
        return Err(UserDataError::Refused("larger than 16 KiB"));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| UserDataError::Refused("not UTF-8"))?;
    if text.contains('\0') {
        return Err(UserDataError::Refused("contains NUL"));
    }
    let first = text.lines().next().unwrap_or_default().trim_end();
    if first != CLOUD_CONFIG_HEADER {
        return Err(UserDataError::Refused("not a #cloud-config document"));
    }
    Ok(())
}

/// Call `attempt` until it is not [`ImdsError::Unreachable`] or the
/// deadline passes, backing off between tries.
///
/// # Errors
/// The last error.
pub fn with_route<T, F>(
    clock: &mut dyn Clock,
    policy: &WaitPolicy,
    log: &mut Logger,
    mut attempt: F,
) -> Result<T, ImdsError>
where
    F: FnMut() -> Result<T, ImdsError>,
{
    let mut backoff = policy.initial;
    let mut logged = false;
    loop {
        match attempt() {
            Err(ImdsError::Unreachable(why)) => {
                if clock.elapsed() + backoff > policy.deadline {
                    return Err(ImdsError::Unreachable(why));
                }
                if !logged {
                    log.info(&format!("userdata: waiting for IMDS ({why})"));
                    logged = true;
                }
                clock.sleep(backoff);
                backoff = backoff.saturating_mul(2).min(policy.max);
            }
            other => return other,
        }
    }
}

/// The instance ID in an IMDS response, when it is one.
fn instance_id_from(bytes: &[u8]) -> Option<String> {
    let id = std::str::from_utf8(bytes).ok()?.trim();
    ec2::is_instance_id(id).then(|| id.to_string())
}

fn write_state(oem_dir: &Path, instance_id: String, boot_id: String) -> Result<(), UserDataError> {
    State {
        instance_id,
        boot_id,
    }
    .write(oem_dir)
    .map_err(|source| UserDataError::Write {
        path: oem_dir.join(crate::state::STATE_FILE_NAME),
        source,
    })
}

/// IMDS is off: the copy on `COS_OEM` stands. Record this boot with the
/// instance ID already recorded, or the one a Nitro instance's DMI board
/// asset tag carries.
fn confirm_copy(
    host: &Host,
    oem_dir: &Path,
    previous: Option<State>,
    boot_id: String,
    why: &str,
    log: &mut Logger,
) -> Result<Outcome, UserDataError> {
    let instance_id = previous
        .map(|s| s.instance_id)
        .or_else(|| ec2::instance_id_from_asset_tag(&host.board_asset_tag))
        .ok_or(UserDataError::NoInstanceId)?;
    write_state(oem_dir, instance_id, boot_id)?;
    log.info(&format!(
        "userdata: IMDS not used ({why}); applying the copy already on COS_OEM"
    ));
    Ok(Outcome::ImdsOff)
}

/// The user's own bytes in what IMDS returned: the whole document, or,
/// for banlieue's envelope, its user part (`None` when it has none) once
/// the enclave request is written to `oem_dir`.
fn user_part<'a>(
    bytes: &'a [u8],
    oem_dir: &Path,
    log: &mut Logger,
) -> Result<Option<&'a [u8]>, UserDataError> {
    if bytes.len() > USER_DATA_MAX_BYTES {
        return Err(UserDataError::Refused("larger than 16 KiB"));
    }
    let Some(envelope) = parse_envelope(bytes)? else {
        return Ok(Some(bytes));
    };
    let changed =
        write_request(oem_dir, envelope.request_body).map_err(|source| UserDataError::Write {
            path: oem_dir.join(REQUEST_FILE_NAME),
            source,
        })?;
    let r = &envelope.request;
    log.info(&format!(
        "userdata: enclave request {} ({} vCPUs, {} MiB, {})",
        if changed { "written" } else { "unchanged" },
        r.cpus,
        r.memory_mib,
        if r.image_sha256.is_some() {
            "with an EIF"
        } else {
            "no EIF"
        }
    ));
    Ok(envelope.user_part)
}

/// Check the user's bytes and write them to `oem_dir`.
fn write_user_data(oem_dir: &Path, bytes: &[u8]) -> Result<Outcome, UserDataError> {
    validate_user_data(bytes)?;
    let changed = write_atomically(
        oem_dir,
        USER_DATA_FILE_NAME,
        TEMP_FILE_NAME,
        bytes,
        USER_DATA_FILE_MODE,
    )
    .map_err(|source| UserDataError::Write {
        path: oem_dir.join(USER_DATA_FILE_NAME),
        source,
    })?;
    if changed {
        return Ok(Outcome::Written(bytes.len()));
    }
    Ok(Outcome::Unchanged)
}

/// The whole `userdata` command with every input injected.
///
/// # Errors
/// [`UserDataError`]; on any error nothing new is recorded for this boot,
/// so `ready` does not report.
pub fn run_with(
    host: &Host,
    oem_dir: &Path,
    imds: &mut dyn Imds,
    clock: &mut dyn Clock,
    policy: &WaitPolicy,
    log: &mut Logger,
) -> Result<Outcome, UserDataError> {
    let g = ec2::gate(host);
    if g != Gate::Act {
        log.info(&format!("userdata: {g:?}, nothing to do"));
        return Ok(Outcome::Skipped(g));
    }
    let boot_id = ec2::boot_id(&host.boot_id).ok_or(UserDataError::NoBootId)?;
    let previous = State::read(oem_dir);

    let token = match with_route(clock, policy, log, || imds.token()) {
        Ok(t) => t,
        Err(ImdsError::Off(why)) => {
            return confirm_copy(host, oem_dir, previous, boot_id, &why, log);
        }
        // After the first boot, an unreachable IMDS is a turned-off one
        // whose address no longer answers at all.
        Err(ImdsError::Unreachable(why)) if previous.is_some() => {
            return confirm_copy(host, oem_dir, previous, boot_id, &why, log);
        }
        Err(e) => return Err(e.into()),
    };

    let instance_id = imds
        .get(&token, imds::INSTANCE_ID_PATH)?
        .and_then(|b| instance_id_from(&b))
        .ok_or(UserDataError::NoInstanceId)?;
    let outcome = match imds.get(&token, imds::USER_DATA_PATH)? {
        None => Outcome::NoUserData,
        Some(bytes) => match user_part(&bytes, oem_dir, log)? {
            None => Outcome::NoUserData,
            Some(part) => write_user_data(oem_dir, part)?,
        },
    };
    write_state(oem_dir, instance_id, boot_id)?;
    match &outcome {
        Outcome::Written(n) => log.info(&format!(
            "userdata: wrote {n} bytes to {}",
            oem_dir.join(USER_DATA_FILE_NAME).display()
        )),
        Outcome::NoUserData => log.info("userdata: the instance has no user data"),
        _ => log.info("userdata: unchanged"),
    }
    Ok(outcome)
}

/// The `userdata` command on a real guest.
///
/// # Errors
/// As [`run_with`].
pub fn run(log: &mut Logger) -> Result<Outcome, UserDataError> {
    run_with(
        &Host::system(),
        Path::new(OEM_DIR),
        &mut HttpImds::system(),
        &mut SystemClock::default(),
        &WaitPolicy::system(),
        log,
    )
}

#[cfg(test)]
#[path = "userdata_tests.rs"]
mod userdata_tests;
