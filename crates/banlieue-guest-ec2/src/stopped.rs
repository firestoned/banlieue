// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `banlieue-ec2-guest enclave-stopped`: report an enclave whose
//! `enclave-run` died (ADR-0197 Decision 3).
//!
//! The enclave lives exactly as long as `enclave-run` holds its descriptor.
//! When `enclave-run` sees the enclave end it reports it itself; when
//! `enclave-run` is what ends (an OOM kill, an abort, a `SIGKILL`, a
//! `systemctl stop` while the system keeps running) the enclave goes with
//! it and nothing in that process can say so. This command is the
//! enclave unit's `ExecStopPost=`, which systemd runs however the service
//! ended, with `$SERVICE_RESULT`, `$EXIT_CODE` and `$EXIT_STATUS` set:
//!
//! - no running marker for this boot: the enclave never ran, or
//!   `enclave-run` already reported its stop; nothing to do;
//! - the system is shutting down or rebooting (`systemctl
//!   is-system-running` says `stopping`): nothing is written, so a pool
//!   never reaps a member in the middle of a reboot (the next boot's
//!   running line follows); `/run` goes with the boot;
//! - otherwise it writes `banlieue-ec2-guest: EnclaveStopped instance=<id>
//!   boot=<boot-id> reason=<word>` once, the word from `$SERVICE_RESULT`
//!   ([`service_reason`]), records the stop and removes the running marker.
//!   After an abnormal death systemd restarts the unit
//!   (`Restart=on-abnormal`), and the new `enclave-run` finds the stop and
//!   repeats the line without starting anything ([`crate::launch`]).
//!
//! When the system state cannot be read, the line is written: a stopped
//! line in a reboot costs a refilled warm member, a missing one leaves a
//! dead enclave reported as running.

use std::path::Path;
use std::process::Command;

use thiserror::Error;

use crate::ec2::{self, Gate, Host};
use crate::kmsg::Logger;
use crate::launch::{instance_id, record_stop, stopped_message};
use crate::markers::Markers;
use crate::ready::READY_LEVEL;
use crate::userdata::OEM_DIR;

/// The variable systemd sets for `ExecStopPost=`: how the service ended.
pub const ENV_SERVICE_RESULT: &str = "SERVICE_RESULT";
/// `exited`, `killed` or `dumped`.
pub const ENV_EXIT_CODE: &str = "EXIT_CODE";
/// The exit status or the signal's name.
pub const ENV_EXIT_STATUS: &str = "EXIT_STATUS";

/// The program asked whether the system is shutting down.
pub const SYSTEMCTL: &str = "systemctl";
/// Its argument.
pub const IS_SYSTEM_RUNNING: &str = "is-system-running";
/// What it prints while the system shuts down or reboots.
pub const SYSTEM_STOPPING: &str = "stopping";
/// What it prints when it cannot tell.
const SYSTEM_UNKNOWN: &str = "unknown";

/// Reason: the unit was stopped (or its process ended on `SIGTERM`) while
/// the system kept running.
pub const REASON_SERVICE_STOPPED: &str = "ServiceStopped";
/// Reason: any result not mapped to its own word.
pub const REASON_SERVICE_FAILED: &str = "ServiceFailed";

/// `$SERVICE_RESULT` values and their reason words.
const SERVICE_REASONS: [(&str, &str); 7] = [
    ("success", REASON_SERVICE_STOPPED),
    ("exit-code", "ServiceExited"),
    ("signal", "Signal"),
    ("core-dump", "CoreDump"),
    ("oom-kill", "OomKill"),
    ("timeout", "Timeout"),
    ("watchdog", "Watchdog"),
];

/// The reason word for a `$SERVICE_RESULT`.
#[must_use]
pub fn service_reason(result: Option<&str>) -> &'static str {
    let Some(result) = result else {
        return REASON_SERVICE_FAILED;
    };
    SERVICE_REASONS
        .iter()
        .find(|(r, _)| *r == result)
        .map_or(REASON_SERVICE_FAILED, |(_, word)| word)
}

/// Whether the system is shutting down, from `systemctl
/// is-system-running`'s output: `None` when it cannot tell.
#[must_use]
pub fn parse_system_state(output: &str) -> Option<bool> {
    match output.trim() {
        "" | SYSTEM_UNKNOWN => None,
        state => Some(state == SYSTEM_STOPPING),
    }
}

/// Whether the system is shutting down or rebooting.
pub trait SystemState {
    /// `Some(true)` while it shuts down, `None` when unknown.
    fn stopping(&self) -> Option<bool>;
}

/// Asks systemd.
#[derive(Debug, Default)]
pub struct Systemctl;

impl SystemState for Systemctl {
    fn stopping(&self) -> Option<bool> {
        // A non-zero exit is normal for every state but `running`; only the
        // printed state matters.
        let out = Command::new(SYSTEMCTL)
            .arg(IS_SYSTEM_RUNNING)
            .output()
            .ok()?;
        parse_system_state(&String::from_utf8_lossy(&out.stdout))
    }
}

/// How the service ended, as systemd tells `ExecStopPost=`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceExit {
    /// `$SERVICE_RESULT`.
    pub result: Option<String>,
    /// `$EXIT_CODE`.
    pub code: Option<String>,
    /// `$EXIT_STATUS`.
    pub status: Option<String>,
}

impl ServiceExit {
    /// From the process environment.
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            result: std::env::var(ENV_SERVICE_RESULT).ok(),
            code: std::env::var(ENV_EXIT_CODE).ok(),
            status: std::env::var(ENV_EXIT_STATUS).ok(),
        }
    }
}

/// Why `enclave-stopped` could not report.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum StoppedError {
    /// The kernel's boot ID could not be read.
    #[error("no boot ID")]
    NoBootId,
}

/// What `enclave-stopped` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Not on EC2, or not an installed boot.
    Skipped(Gate),
    /// No enclave was running on this boot: nothing to report.
    NotRunning,
    /// The system is shutting down: nothing written.
    Shutdown,
    /// The stopped line was written with this reason.
    Reported(&'static str),
}

/// The whole `enclave-stopped` command with every input injected.
///
/// # Errors
/// [`StoppedError`].
pub fn run_with(
    host: &Host,
    oem_dir: &Path,
    markers: &Markers,
    service: &ServiceExit,
    system: &dyn SystemState,
    log: &mut Logger,
) -> Result<Outcome, StoppedError> {
    let g = ec2::gate(host);
    if g != Gate::Act {
        log.info(&format!("enclave-stopped: {g:?}, nothing to do"));
        return Ok(Outcome::Skipped(g));
    }
    let boot_id = ec2::boot_id(&host.boot_id).ok_or(StoppedError::NoBootId)?;
    if !markers.running_on(&boot_id) {
        log.info("enclave-stopped: no enclave was running on this boot");
        return Ok(Outcome::NotRunning);
    }
    let detail = format!(
        "result={} code={} status={}",
        service.result.as_deref().unwrap_or("-"),
        service.code.as_deref().unwrap_or("-"),
        service.status.as_deref().unwrap_or("-")
    );
    if system.stopping() == Some(true) {
        log.info(&format!(
            "enclave-stopped: the system is shutting down ({detail}); no stopped line"
        ));
        return Ok(Outcome::Shutdown);
    }
    let reason = service_reason(service.result.as_deref());
    log.info(&format!("enclave-stopped: enclave-run ended ({detail})"));
    record_stop(markers, &boot_id, reason, log);
    // No instance ID anywhere would already have kept `enclave-run` from
    // starting; say so rather than write a line no provider can match.
    let Some(id) = instance_id(host, oem_dir) else {
        log.error("enclave-stopped: no instance ID; stop recorded, no console line");
        return Ok(Outcome::Reported(reason));
    };
    log.log(READY_LEVEL, &stopped_message(&id, &boot_id, reason));
    Ok(Outcome::Reported(reason))
}

/// The `enclave-stopped` command on a real guest.
///
/// # Errors
/// As [`run_with`].
pub fn run(log: &mut Logger) -> Result<Outcome, StoppedError> {
    run_with(
        &Host::system(),
        Path::new(OEM_DIR),
        &Markers::system(),
        &ServiceExit::from_env(),
        &Systemctl,
        log,
    )
}

#[cfg(test)]
#[path = "stopped_tests.rs"]
mod stopped_tests;
