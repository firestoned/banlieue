// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `banlieue-ec2-guest grow`: grow `COS_PERSISTENT` to fill the volume,
//! online (ADR-0175 Decisions 2 and 5, finding 5).
//!
//! The published template is small; the `EC2Machine`'s volume is sized by
//! its storage class. On an installed boot on EC2:
//!
//! 1. find the partition by label, its disk from the sysfs parent, and its
//!    LUKS mapping when sealed ([`crate::topology`]);
//! 2. when the GPT's backup is short of the disk's end, write the backup
//!    array and header at the end, then the primary array and header with
//!    the partition extended to the new last usable sector, then the
//!    protective MBR ([`crate::gpt`], CRC-32 in the helper, no `growpart`);
//! 3. when the kernel's view of the partition differs from the GPT's, tell
//!    it with `BLKPG_RESIZE_PARTITION` (the partition is mounted, so the
//!    table cannot be re-read);
//! 4. then `cryptsetup resize <mapping>` when sealed (the volume key is in
//!    the kernel keyring: no passphrase);
//! 5. and `resize2fs <device>` when the ext4 superblock says the filesystem
//!    is smaller than its device.
//!
//! Each step decides from the disk, not from a marker, so a restart is a
//! no-op and a crash between steps is finished by the next boot. Programs
//! run directly ([`crate::system::System::run`]), never through a shell.

use std::io;
use std::path::Path;

use thiserror::Error;

use crate::ec2::{self, Gate, Host};
use crate::ext4::{self, SUPERBLOCK_LEN, SUPERBLOCK_OFFSET};
use crate::gpt::{self, Extent, GptError, MBR_LEN, Plan};
use crate::kmsg::Logger;
use crate::system::{BlockDevice, RealSystem, System};
use crate::topology::{Paths, Persistent, TopologyError};

/// Resizes an open LUKS mapping to its device.
pub const CRYPTSETUP: &str = "cryptsetup";

/// Grows a mounted ext4 filesystem to its device.
pub const RESIZE2FS: &str = "resize2fs";

/// Why `grow` failed.
#[derive(Debug, Error)]
pub enum GrowError {
    /// The partition, its disk or its mapping could not be found.
    #[error(transparent)]
    Topology(#[from] TopologyError),
    /// The GPT was refused; nothing was written.
    #[error(transparent)]
    Gpt(#[from] GptError),
    /// Reading or writing a device failed.
    #[error("{what}: {source}")]
    Io {
        /// What was being done.
        what: String,
        /// The error.
        source: io::Error,
    },
    /// A program exited non-zero.
    #[error("{0} failed")]
    Command(String),
}

fn io_err(what: impl Into<String>) -> impl FnOnce(io::Error) -> GrowError {
    let what = what.into();
    move |source| GrowError::Io { what, source }
}

/// What `grow` changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Changes {
    /// The GPT was rewritten.
    pub gpt: bool,
    /// The kernel was told the partition's new size.
    pub kernel: bool,
    /// The LUKS mapping was resized.
    pub mapping: bool,
    /// The filesystem was grown.
    pub filesystem: bool,
}

impl Changes {
    fn any(self) -> bool {
        self.gpt || self.kernel || self.mapping || self.filesystem
    }
}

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

/// Step 2: plan and write the GPT. Returns the partition's extent after,
/// and whether anything was written.
///
/// # Errors
/// A refused GPT (nothing written) or an I/O error.
pub fn grow_gpt(
    disk: &mut dyn BlockDevice,
    sector_size: usize,
    number: u32,
    log: &mut Logger,
) -> Result<(Extent, bool), GrowError> {
    let ss = sector_size as u64;
    let disk_sectors = disk.size_bytes().map_err(io_err("sizing the disk"))? / ss;
    let mut primary = vec![0u8; sector_size];
    disk.read_at(gpt::PRIMARY_HEADER_LBA * ss, &mut primary)
        .map_err(io_err("reading the GPT header"))?;
    let header = gpt::parse_header(&primary)?;
    let mut entries = vec![0u8; header.entries_len()];
    disk.read_at(header.entries_lba * ss, &mut entries)
        .map_err(io_err("reading the partition array"))?;

    let grown = match gpt::plan(&primary, &entries, sector_size, disk_sectors, number)? {
        Plan::Filled(extent) => return Ok((extent, false)),
        Plan::Grow(g) => g,
    };
    // Backup first: until the primary is rewritten, the old GPT is intact
    // and still valid, so a crash part-way leaves a disk that boots.
    disk.write_at(grown.backup_entries_lba * ss, &grown.entries)
        .map_err(io_err("writing the backup partition array"))?;
    disk.write_at(grown.backup_header_lba * ss, &grown.backup_header)
        .map_err(io_err("writing the backup GPT header"))?;
    disk.sync().map_err(io_err("syncing the backup GPT"))?;
    disk.write_at(grown.primary_entries_lba * ss, &grown.entries)
        .map_err(io_err("writing the partition array"))?;
    disk.write_at(gpt::PRIMARY_HEADER_LBA * ss, &grown.primary_header)
        .map_err(io_err("writing the GPT header"))?;
    disk.sync().map_err(io_err("syncing the GPT"))?;

    let mut mbr = vec![0u8; MBR_LEN];
    disk.read_at(0, &mut mbr)
        .map_err(io_err("reading the MBR"))?;
    if let Some(updated) = gpt::protective_mbr_update(&mbr, disk_sectors) {
        disk.write_at(0, &updated)
            .map_err(io_err("writing the protective MBR"))?;
        disk.sync().map_err(io_err("syncing the MBR"))?;
    }
    log.info(&format!(
        "grow: partition {number} extended from {} to {} bytes",
        grown.before.bytes(sector_size),
        grown.after.bytes(sector_size)
    ));
    Ok((grown.after, true))
}

/// Step 5: grow the filesystem on `device` (whose kernel size is
/// `device_bytes`) when its superblock says it is smaller. A device that is
/// not ext4 is logged and left alone.
///
/// # Errors
/// Reading the superblock fails, or `resize2fs` fails.
pub fn grow_filesystem(
    sys: &mut dyn System,
    device: &Path,
    device_bytes: u64,
    log: &mut Logger,
) -> Result<bool, GrowError> {
    let mut sb = vec![0u8; SUPERBLOCK_LEN];
    {
        let mut dev = sys
            .open(device, false)
            .map_err(io_err(format!("opening {}", device.display())))?;
        dev.read_at(SUPERBLOCK_OFFSET, &mut sb)
            .map_err(io_err("reading the superblock"))?;
    }
    let Some(size) = ext4::parse_superblock(&sb) else {
        log.info(&format!(
            "grow: {} is not ext4; filesystem not resized",
            device.display()
        ));
        return Ok(false);
    };
    if !size.can_grow_into(device_bytes) {
        return Ok(false);
    }
    let arg = path_arg(device)?;
    run_program(sys, RESIZE2FS, &[arg])?;
    log.info(&format!(
        "grow: filesystem grown from {} bytes to fill {device_bytes}",
        size.bytes()
    ));
    Ok(true)
}

fn path_arg(path: &Path) -> Result<&str, GrowError> {
    path.to_str().ok_or_else(|| GrowError::Io {
        what: format!("{} is not UTF-8", path.display()),
        source: io::Error::from(io::ErrorKind::InvalidInput),
    })
}

fn run_program(sys: &mut dyn System, program: &str, args: &[&str]) -> Result<(), GrowError> {
    let ok = sys
        .run(program, args)
        .map_err(io_err(format!("running {program}")))?;
    if !ok {
        return Err(GrowError::Command(format!("{program} {}", args.join(" "))));
    }
    Ok(())
}

/// Steps 1 to 5 for a found partition.
///
/// # Errors
/// As the steps.
pub fn grow_persistent(
    paths: &Paths,
    p: &Persistent,
    sys: &mut dyn System,
    log: &mut Logger,
) -> Result<Changes, GrowError> {
    let sector_size = paths.logical_block_size(&p.disk)?;
    let disk_path = paths.disk_device(p);
    let mut changes = Changes::default();
    {
        let mut disk = sys
            .open(&disk_path, true)
            .map_err(io_err(format!("opening {}", disk_path.display())))?;
        let (extent, written) = grow_gpt(disk.as_mut(), sector_size, p.number, log)?;
        changes.gpt = written;
        let want = extent.bytes(sector_size);
        if paths.size_bytes(&p.partition)? != want {
            disk.resize_partition(p.number, extent.first * sector_size as u64, want)
                .map_err(io_err(format!(
                    "resizing partition {} in the kernel",
                    p.number
                )))?;
            changes.kernel = true;
        }
    }
    if let Some(mapping) = &p.luks
        && changes.kernel
    {
        run_program(sys, CRYPTSETUP, &["resize", &mapping.name])?;
        changes.mapping = true;
    }
    let fs_device = paths.filesystem_device(p);
    let fs_bytes = paths.size_bytes(Paths::filesystem_kernel_name(p))?;
    changes.filesystem = grow_filesystem(sys, &fs_device, fs_bytes, log)?;
    Ok(changes)
}

/// The whole `grow` command with every input injected.
///
/// # Errors
/// As [`grow_persistent`].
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
    let p = paths.locate()?;
    let changes = grow_persistent(paths, &p, sys, log)?;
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
