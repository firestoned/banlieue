// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! What `userdata` leaves for `ready` (ADR-0175 Decisions 5 and 6).
//!
//! `userdata` runs in the initramfs stage; `ready` runs from a unit much
//! later in the same boot. Between them is a small file on `COS_OEM`,
//! `/oem/.banlieue-ec2-guest.state` (a dot file without `.yaml`, so Kairos
//! never applies it), holding two lines:
//!
//! ```text
//! instance=i-0123456789abcdef0
//! boot=<the kernel's boot ID when user data was applied>
//! ```
//!
//! `ready` reports only when `boot` is **this** boot's ID: user data was
//! fetched (or, with IMDS turned off, the copy on `COS_OEM` was confirmed)
//! on this boot, before the stages that apply it. The instance ID is kept
//! across boots because IMDS is turned off after the first ready
//! (ADR-0174 Decision 3), so later boots cannot ask for it again.

use std::fs;
use std::io;
use std::path::Path;

use crate::ec2::is_instance_id;
use crate::oemfile::write_atomically;

/// The state file's name in `/oem`.
pub const STATE_FILE_NAME: &str = ".banlieue-ec2-guest.state";

/// The temporary file it is written through.
const STATE_TEMP_NAME: &str = ".banlieue-ec2-guest.state.tmp";

/// Owner read/write only, like the user data beside it.
pub const STATE_FILE_MODE: u32 = 0o600;

/// Largest state file read.
const MAX_STATE_BYTES: usize = 256;

/// Largest boot ID accepted (a UUID is 36 characters).
const MAX_BOOT_ID_LEN: usize = 64;

const INSTANCE_KEY: &str = "instance=";
const BOOT_KEY: &str = "boot=";

/// The state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    /// This instance's ID.
    pub instance_id: String,
    /// The boot on which user data was last applied.
    pub boot_id: String,
}

fn is_boot_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_BOOT_ID_LEN
        && value.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

impl State {
    /// The file's content.
    #[must_use]
    pub fn render(&self) -> String {
        format!(
            "{INSTANCE_KEY}{}\n{BOOT_KEY}{}\n",
            self.instance_id, self.boot_id
        )
    }

    /// Parse the file's content: exactly the two lines, in order, each
    /// value well formed. Anything else is no state at all.
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_STATE_BYTES {
            return None;
        }
        let text = std::str::from_utf8(bytes).ok()?;
        let mut lines = text.lines();
        let instance_id = lines.next()?.strip_prefix(INSTANCE_KEY)?;
        let boot_id = lines.next()?.strip_prefix(BOOT_KEY)?;
        if lines.next().is_some() || !is_instance_id(instance_id) || !is_boot_id(boot_id) {
            return None;
        }
        Some(Self {
            instance_id: instance_id.to_string(),
            boot_id: boot_id.to_string(),
        })
    }

    /// The state in `oem_dir`, or `None` when absent or unreadable.
    #[must_use]
    pub fn read(oem_dir: &Path) -> Option<Self> {
        Self::parse(&fs::read(oem_dir.join(STATE_FILE_NAME)).ok()?)
    }

    /// Write the state to `oem_dir`, atomically.
    ///
    /// # Errors
    /// Any I/O error.
    pub fn write(&self, oem_dir: &Path) -> io::Result<()> {
        write_atomically(
            oem_dir,
            STATE_FILE_NAME,
            STATE_TEMP_NAME,
            self.render().as_bytes(),
            STATE_FILE_MODE,
        )
        .map(|_| ())
    }
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod state_tests;
