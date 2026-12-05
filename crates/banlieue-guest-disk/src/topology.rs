// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Finding the persistent partition, its disk and its LUKS mapping from
//! `/dev` and sysfs (ADR-0175 Decision 5, finding 5).
//!
//! The partition is found by its label (`/dev/disk/by-label/COS_PERSISTENT`),
//! which names either the partition itself or, on a sealed image, the open
//! `dm-crypt` mapping on it; either way both are found:
//!
//! - a `dm-*` device is a LUKS mapping when its `dm/uuid` starts with
//!   `CRYPT-LUKS`; its one `slaves/` entry is the partition;
//! - a partition's one `holders/` entry, when it is such a mapping, is the
//!   mapping (udev may point the label at the LUKS header instead of the
//!   filesystem inside it).
//!
//! The disk is the partition's **sysfs parent** (`/sys/class/block/<part>`
//! resolves to `.../<disk>/<part>`), never `lsblk`'s `PKNAME`, which named
//! the partition itself on NVMe in the trial.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::sysfs::trim_sysfs;

/// Kairos's persistent partition's label.
pub const PERSISTENT_LABEL: &str = "COS_PERSISTENT";

/// `/dev`.
pub const DEV_DIR: &str = "/dev";

/// Every block device, partitions included, by kernel name.
pub const SYS_BLOCK_DIR: &str = "/sys/class/block";

/// Where udev links filesystem labels.
const BY_LABEL_DIR: &str = "disk/by-label";

/// Where device-mapper names its devices under `/dev`.
const MAPPER_DIR: &str = "mapper";

/// A `dm-crypt` LUKS mapping's `dm/uuid` prefix.
const LUKS_DM_UUID_PREFIX: &str = "CRYPT-LUKS";

/// sysfs reports sizes in 512-byte units, whatever the sector size.
pub const SYSFS_SECTOR_BYTES: u64 = 512;

/// Why the partition could not be found.
#[derive(Debug, Error)]
pub enum TopologyError {
    /// No `/dev/disk/by-label/COS_PERSISTENT`.
    #[error("no device labelled {PERSISTENT_LABEL}: {0}")]
    NoLabel(io::Error),
    /// A sysfs file was missing or unreadable.
    #[error("reading {path}: {source}")]
    Sysfs {
        /// The file.
        path: PathBuf,
        /// The error.
        source: io::Error,
    },
    /// The layout is not one `grow` handles.
    #[error("{0}")]
    Unsupported(String),
}

/// Where the persistent partition is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Persistent {
    /// The partition's kernel name (`nvme0n1p5`).
    pub partition: String,
    /// Its number on the disk (`5`).
    pub number: u32,
    /// The disk's kernel name (`nvme0n1`).
    pub disk: String,
    /// The LUKS mapping on the partition: its kernel name (`dm-0`) and its
    /// device-mapper name, when the partition is sealed.
    pub luks: Option<Mapping>,
}

/// An open `dm-crypt` LUKS mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapping {
    /// Kernel name (`dm-0`).
    pub kernel_name: String,
    /// Device-mapper name (what `cryptsetup resize` takes).
    pub name: String,
}

/// The `/dev` and sysfs directories `grow` reads: the system's, or a test's.
#[derive(Debug, Clone)]
pub struct Paths {
    /// `/dev`.
    pub dev_dir: PathBuf,
    /// `/sys/class/block`.
    pub sys_block: PathBuf,
}

impl Paths {
    /// The paths on a real guest.
    #[must_use]
    pub fn system() -> Self {
        Self {
            dev_dir: DEV_DIR.into(),
            sys_block: SYS_BLOCK_DIR.into(),
        }
    }

    /// `/dev/<disk>`.
    #[must_use]
    pub fn disk_device(&self, p: &Persistent) -> PathBuf {
        self.dev_dir.join(&p.disk)
    }

    /// The device holding the filesystem: the mapping when sealed, the
    /// partition otherwise.
    #[must_use]
    pub fn filesystem_device(&self, p: &Persistent) -> PathBuf {
        match &p.luks {
            Some(m) => self.dev_dir.join(MAPPER_DIR).join(&m.name),
            None => self.dev_dir.join(&p.partition),
        }
    }

    /// Kernel name of the device holding the filesystem.
    #[must_use]
    pub fn filesystem_kernel_name(p: &Persistent) -> &str {
        p.luks.as_ref().map_or(&p.partition, |m| &m.kernel_name)
    }

    fn read(&self, name: &str, file: &str) -> Result<String, TopologyError> {
        let path = self.sys_block.join(name).join(file);
        let content = fs::read(&path).map_err(|source| TopologyError::Sysfs {
            path: path.clone(),
            source,
        })?;
        Ok(String::from_utf8_lossy(trim_sysfs(&content)).into_owned())
    }

    fn read_number(&self, name: &str, file: &str) -> Result<u64, TopologyError> {
        let text = self.read(name, file)?;
        text.parse().map_err(|_| {
            TopologyError::Unsupported(format!("{name}/{file} is not a number: {text:?}"))
        })
    }

    /// A device's size in bytes, as the kernel sees it now.
    ///
    /// # Errors
    /// The sysfs file is missing or not a number.
    pub fn size_bytes(&self, kernel_name: &str) -> Result<u64, TopologyError> {
        Ok(self.read_number(kernel_name, "size")? * SYSFS_SECTOR_BYTES)
    }

    /// A disk's logical sector size.
    ///
    /// # Errors
    /// The sysfs file is missing or not a number.
    pub fn logical_block_size(&self, disk: &str) -> Result<usize, TopologyError> {
        let n = self.read_number(disk, "queue/logical_block_size")?;
        usize::try_from(n)
            .ok()
            .filter(|n| n.is_power_of_two() && *n >= SYSFS_SECTOR_BYTES as usize)
            .ok_or_else(|| TopologyError::Unsupported(format!("{disk}: sector size {n}")))
    }

    /// The mapping `name` is, when it is a `dm-crypt` LUKS device.
    fn luks_mapping(&self, name: &str) -> Result<Option<Mapping>, TopologyError> {
        if !self.sys_block.join(name).join("dm").is_dir() {
            return Ok(None);
        }
        let uuid = self.read(name, "dm/uuid")?;
        if !uuid.starts_with(LUKS_DM_UUID_PREFIX) {
            return Err(TopologyError::Unsupported(format!(
                "{name} is a device-mapper device but not a LUKS mapping"
            )));
        }
        let dm_name = self.read(name, "dm/name")?;
        if dm_name.is_empty() || dm_name.contains('/') {
            return Err(TopologyError::Unsupported(format!(
                "{name} has an unusable device-mapper name"
            )));
        }
        Ok(Some(Mapping {
            kernel_name: name.to_string(),
            name: dm_name,
        }))
    }

    /// The one entry of `<name>/<dir>`, or `None` when it is empty or
    /// missing; more than one is unsupported.
    fn only_entry(&self, name: &str, dir: &str) -> Result<Option<String>, TopologyError> {
        let Ok(entries) = fs::read_dir(self.sys_block.join(name).join(dir)) else {
            return Ok(None);
        };
        let names: Vec<String> = entries
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        match names.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(one.clone())),
            _ => Err(TopologyError::Unsupported(format!(
                "{name} has more than one entry in {dir}"
            ))),
        }
    }

    /// Find the persistent partition.
    ///
    /// # Errors
    /// [`TopologyError`]: no such label, a sysfs file missing, or a layout
    /// (a stacked or non-LUKS mapping, a whole-disk filesystem) `grow` does
    /// not handle.
    pub fn locate(&self) -> Result<Persistent, TopologyError> {
        let link = self.dev_dir.join(BY_LABEL_DIR).join(PERSISTENT_LABEL);
        let target = fs::canonicalize(&link).map_err(TopologyError::NoLabel)?;
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| TopologyError::Unsupported("label has no target".to_string()))?;

        let (partition, luks) = match self.luks_mapping(&name)? {
            Some(mapping) => {
                let slave = self.only_entry(&name, "slaves")?.ok_or_else(|| {
                    TopologyError::Unsupported(format!("{name} has no underlying device"))
                })?;
                (slave, Some(mapping))
            }
            None => {
                let holder = match self.only_entry(&name, "holders")? {
                    Some(h) => self.luks_mapping(&h)?,
                    None => None,
                };
                (name, holder)
            }
        };

        let number = self.read_number(&partition, "partition")?;
        let number = u32::try_from(number)
            .map_err(|_| TopologyError::Unsupported(format!("{partition}: partition {number}")))?;
        let resolved = fs::canonicalize(self.sys_block.join(&partition)).map_err(|source| {
            TopologyError::Sysfs {
                path: self.sys_block.join(&partition),
                source,
            }
        })?;
        let disk = resolved
            .parent()
            .and_then(Path::file_name)
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| TopologyError::Unsupported(format!("{partition} has no parent")))?;
        if !self.sys_block.join(&disk).is_dir()
            || self.sys_block.join(&disk).join("partition").exists()
        {
            return Err(TopologyError::Unsupported(format!(
                "{partition}'s parent {disk} is not a disk"
            )));
        }
        Ok(Persistent {
            partition,
            number,
            disk,
            luks,
        })
    }
}

#[cfg(test)]
#[path = "topology_tests.rs"]
mod topology_tests;
