// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Where the guest is: EC2 or not, which Kairos boot mode, which boot.
//!
//! The same image boots on libvirt, Cloud Hypervisor or another cloud when a
//! `VMImage` has sources for several classes (ADR-0175 Decision 1), so every
//! action is gated on EC2's DMI identity, the same gate the cloud-config
//! layer uses: `sys_vendor` **and** `board_vendor` both `Amazon EC2`.

use std::fs;
use std::path::Path;

/// What EC2 puts in both DMI vendor fields.
pub const EC2_DMI_VENDOR: &str = "Amazon EC2";

/// Where the kernel exposes the system vendor.
pub const SYS_VENDOR_PATH: &str = "/sys/class/dmi/id/sys_vendor";

/// Where the kernel exposes the board vendor.
pub const BOARD_VENDOR_PATH: &str = "/sys/class/dmi/id/board_vendor";

/// Where the kernel exposes the board asset tag, which a Nitro instance
/// sets to its instance ID.
pub const BOARD_ASSET_TAG_PATH: &str = "/sys/class/dmi/id/board_asset_tag";

/// This boot's random ID, the same in the initramfs and the real root.
pub const BOOT_ID_PATH: &str = "/proc/sys/kernel/random/boot_id";

/// Directory holding Kairos's boot-mode marker files.
pub const KAIROS_MODE_DIR: &str = "/run/cos";

/// Marker of a boot from the active image.
pub const ACTIVE_MODE_FILE: &str = "active_mode";
/// Marker of a boot from the passive (fallback) image.
pub const PASSIVE_MODE_FILE: &str = "passive_mode";
/// Marker of a boot into recovery.
pub const RECOVERY_MODE_FILE: &str = "recovery_mode";

/// The prefix of every EC2 instance ID.
const INSTANCE_ID_PREFIX: &str = "i-";
/// Hex digits in an old (short) instance ID.
const INSTANCE_ID_SHORT_HEX: usize = 8;
/// Hex digits in a current (long) instance ID.
const INSTANCE_ID_LONG_HEX: usize = 17;

/// `content` with the kernel's newline (and any space or NUL padding)
/// trimmed from both ends; nothing else is changed.
#[must_use]
pub fn trim_sysfs(content: &[u8]) -> &[u8] {
    let pad = |b: &u8| b.is_ascii_whitespace() || *b == 0;
    let Some(end) = content.iter().rposition(|b| !pad(b)) else {
        return &content[..0];
    };
    let start = content.iter().position(|b| !pad(b)).unwrap_or(end);
    &content[start..=end]
}

/// One DMI vendor file's content names EC2.
#[must_use]
pub fn vendor_is_ec2(content: &[u8]) -> bool {
    trim_sysfs(content) == EC2_DMI_VENDOR.as_bytes()
}

/// True when both vendor files name EC2. An unreadable or absent file is
/// "not EC2": the helper then does nothing.
#[must_use]
pub fn is_ec2(sys_vendor: &Path, board_vendor: &Path) -> bool {
    let reads_ec2 = |p: &Path| fs::read(p).is_ok_and(|c| vendor_is_ec2(&c));
    reads_ec2(sys_vendor) && reads_ec2(board_vendor)
}

/// A well-formed EC2 instance ID: `i-` and 8 or 17 lowercase hex digits.
/// Anything else (a control character, a space, a longer string) is
/// refused, so it can neither split the console line nor name something
/// other than an instance.
#[must_use]
pub fn is_instance_id(value: &str) -> bool {
    let Some(hex) = value.strip_prefix(INSTANCE_ID_PREFIX) else {
        return false;
    };
    matches!(hex.len(), INSTANCE_ID_SHORT_HEX | INSTANCE_ID_LONG_HEX)
        && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The instance ID a Nitro instance writes to the DMI board asset tag, when
/// the file holds one. A Xen instance's tag does not, so this is a
/// fallback, never the first source.
#[must_use]
pub fn instance_id_from_asset_tag(path: &Path) -> Option<String> {
    let content = fs::read(path).ok()?;
    let value = std::str::from_utf8(trim_sysfs(&content)).ok()?;
    is_instance_id(value).then(|| value.to_string())
}

/// This boot's ID, or `None` when it cannot be read.
#[must_use]
pub fn boot_id(path: &Path) -> Option<String> {
    let content = fs::read(path).ok()?;
    let value = std::str::from_utf8(trim_sysfs(&content)).ok()?;
    (!value.is_empty()).then(|| value.to_string())
}

/// The Kairos boot mode, from the marker files in `/run/cos`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootMode {
    /// Booted from the installed active image.
    Active,
    /// Booted from the installed passive (fallback) image.
    Passive,
    /// Booted into recovery.
    Recovery,
    /// No marker: a live medium, or not Kairos.
    Unknown,
}

impl BootMode {
    /// A boot from the installed disk, the only one on which the helper
    /// acts (ADR-0175 Decision 5).
    #[must_use]
    pub fn is_installed(self) -> bool {
        matches!(self, Self::Active | Self::Passive)
    }
}

/// The boot mode recorded under `dir`. Recovery wins over any other marker,
/// so a confused marker set never reports ready from recovery.
#[must_use]
pub fn boot_mode(dir: &Path) -> BootMode {
    if dir.join(RECOVERY_MODE_FILE).exists() {
        return BootMode::Recovery;
    }
    if dir.join(ACTIVE_MODE_FILE).exists() {
        return BootMode::Active;
    }
    if dir.join(PASSIVE_MODE_FILE).exists() {
        return BootMode::Passive;
    }
    BootMode::Unknown
}

/// Where the guest is: the files every subcommand reads before acting.
#[derive(Debug, Clone)]
pub struct Host {
    /// DMI `sys_vendor`.
    pub sys_vendor: std::path::PathBuf,
    /// DMI `board_vendor`.
    pub board_vendor: std::path::PathBuf,
    /// DMI `board_asset_tag`.
    pub board_asset_tag: std::path::PathBuf,
    /// Kairos's boot-mode marker directory.
    pub mode_dir: std::path::PathBuf,
    /// The kernel's boot ID.
    pub boot_id: std::path::PathBuf,
}

impl Host {
    /// The paths on a real guest.
    #[must_use]
    pub fn system() -> Self {
        Self {
            sys_vendor: SYS_VENDOR_PATH.into(),
            board_vendor: BOARD_VENDOR_PATH.into(),
            board_asset_tag: BOARD_ASSET_TAG_PATH.into(),
            mode_dir: KAIROS_MODE_DIR.into(),
            boot_id: BOOT_ID_PATH.into(),
        }
    }

    /// Both DMI vendor files name EC2.
    #[must_use]
    pub fn is_ec2(&self) -> bool {
        is_ec2(&self.sys_vendor, &self.board_vendor)
    }

    /// The Kairos boot mode.
    #[must_use]
    pub fn boot_mode(&self) -> BootMode {
        boot_mode(&self.mode_dir)
    }
}

/// Why a subcommand did nothing: the gate every one of them checks first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// On EC2 and on an installed boot: act.
    Act,
    /// Not on EC2.
    NotEc2,
    /// On EC2, but not an installed boot.
    NotInstalledBoot(BootMode),
}

/// The gate for `host`.
#[must_use]
pub fn gate(host: &Host) -> Gate {
    if !host.is_ec2() {
        return Gate::NotEc2;
    }
    let mode = host.boot_mode();
    if !mode.is_installed() {
        return Gate::NotInstalledBoot(mode);
    }
    Gate::Act
}

#[cfg(test)]
#[path = "ec2_tests.rs"]
mod ec2_tests;
