// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! What `enclave` and `enclave-run` leave for `ready`, in
//! `/run/banlieue-ec2-guest` (a tmpfs, so nothing outlives the boot):
//!
//! - `enclave-carved`: the boot ID, once `enclave` carved the CPUs and
//!   hugepages (or found them carved) on this boot;
//! - `enclave-running`: the boot ID, once `enclave-run` echoed the
//!   enclave's heartbeat; removed when the enclave stops;
//! - `enclave-refused`: the reason word, when either refused. Sticky for
//!   the boot: nothing removes it, so `ready` never reports after a refusal;
//! - `enclave-stopped`: the boot ID and the stop's reason word, once an
//!   enclave that ran on this boot stopped (written by `enclave-run`, or by
//!   `enclave-stopped` when `enclave-run` itself died). Sticky for the boot:
//!   `enclave-run` never starts an enclave again on a boot that has it.
//!
//! Each is one small file written through a temporary file and `rename`.

use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::oemfile::write_atomically;

/// The helper's run-time directory.
pub const RUN_DIR: &str = "/run/banlieue-ec2-guest";

/// The carved marker's name.
pub const CARVED_FILE_NAME: &str = "enclave-carved";
/// The running marker's name.
pub const RUNNING_FILE_NAME: &str = "enclave-running";
/// The refused marker's name.
pub const REFUSED_FILE_NAME: &str = "enclave-refused";
/// The stopped marker's name.
pub const STOPPED_FILE_NAME: &str = "enclave-stopped";

/// Between the boot ID and the reason in the stopped marker.
const STOPPED_SEPARATOR: char = ' ';

/// Readable by any local reader; nothing in them is secret.
pub const MARKER_FILE_MODE: u32 = 0o644;
/// The directory's mode.
pub const RUN_DIR_MODE: u32 = 0o755;

/// Largest marker read.
const MAX_MARKER_BYTES: usize = 128;

const TEMP_SUFFIX: &str = ".tmp";

/// The markers under one directory.
#[derive(Debug, Clone)]
pub struct Markers {
    dir: PathBuf,
}

impl Markers {
    /// The markers on a real guest.
    #[must_use]
    pub fn system() -> Self {
        Self::at(Path::new(RUN_DIR))
    }

    /// The markers under `dir` (a temporary directory in tests).
    #[must_use]
    pub fn at(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
        }
    }

    /// The directory.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn write(&self, name: &str, value: &str) -> io::Result<()> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(RUN_DIR_MODE)
            .create(&self.dir)?;
        // The umask applies to `create`; set the mode explicitly.
        fs::set_permissions(&self.dir, fs::Permissions::from_mode(RUN_DIR_MODE))?;
        let temp = format!("{name}{TEMP_SUFFIX}");
        write_atomically(
            &self.dir,
            name,
            &temp,
            format!("{value}\n").as_bytes(),
            MARKER_FILE_MODE,
        )
        .map(|_| ())
    }

    fn read(&self, name: &str) -> Option<String> {
        let bytes = fs::read(self.dir.join(name)).ok()?;
        if bytes.len() > MAX_MARKER_BYTES {
            return None;
        }
        let text = std::str::from_utf8(&bytes).ok()?.trim();
        (!text.is_empty()).then(|| text.to_string())
    }

    fn holds(&self, name: &str, boot_id: &str) -> bool {
        self.read(name).is_some_and(|v| v == boot_id)
    }

    /// Record that the carve is in place on boot `boot_id`.
    ///
    /// # Errors
    /// Any I/O error.
    pub fn write_carved(&self, boot_id: &str) -> io::Result<()> {
        self.write(CARVED_FILE_NAME, boot_id)
    }

    /// The carve is in place on boot `boot_id`.
    #[must_use]
    pub fn carved_on(&self, boot_id: &str) -> bool {
        self.holds(CARVED_FILE_NAME, boot_id)
    }

    /// Record that the enclave runs (its heartbeat was echoed) on boot
    /// `boot_id`.
    ///
    /// # Errors
    /// Any I/O error.
    pub fn write_running(&self, boot_id: &str) -> io::Result<()> {
        self.write(RUNNING_FILE_NAME, boot_id)
    }

    /// The enclave runs on boot `boot_id`.
    #[must_use]
    pub fn running_on(&self, boot_id: &str) -> bool {
        self.holds(RUNNING_FILE_NAME, boot_id)
    }

    /// The enclave stopped: remove the running marker.
    ///
    /// # Errors
    /// Any I/O error but an absent file.
    pub fn clear_running(&self) -> io::Result<()> {
        match fs::remove_file(self.dir.join(RUNNING_FILE_NAME)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Record a refusal under `reason`.
    ///
    /// # Errors
    /// Any I/O error.
    pub fn write_refused(&self, reason: &str) -> io::Result<()> {
        self.write(REFUSED_FILE_NAME, reason)
    }

    /// The refusal's reason word, when there was one on this boot.
    #[must_use]
    pub fn refused(&self) -> Option<String> {
        self.read(REFUSED_FILE_NAME)
    }

    /// Record that the enclave that ran on boot `boot_id` stopped, and why.
    ///
    /// # Errors
    /// Any I/O error.
    pub fn write_stopped(&self, boot_id: &str, reason: &str) -> io::Result<()> {
        self.write(
            STOPPED_FILE_NAME,
            &format!("{boot_id}{STOPPED_SEPARATOR}{reason}"),
        )
    }

    /// The stop's reason word, when an enclave stopped on boot `boot_id`.
    #[must_use]
    pub fn stopped_on(&self, boot_id: &str) -> Option<String> {
        let value = self.read(STOPPED_FILE_NAME)?;
        let (boot, reason) = value.split_once(STOPPED_SEPARATOR)?;
        (boot == boot_id && !reason.is_empty()).then(|| reason.to_string())
    }
}

#[cfg(test)]
#[path = "markers_tests.rs"]
mod markers_tests;
