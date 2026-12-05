// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Growing a Kairos guest's `COS_PERSISTENT` partition to fill its disk,
//! online, shared by every in-guest cloud helper (ADR-0175 Decision 5,
//! ADR-0184 Decision 2).
//!
//! A pre-laid image (ADR-0113) is laid out for `prelay.diskSizeGiB`; the
//! cloud gives the instance a larger disk. Each helper finds out whether it
//! runs on its own cloud and on an installed boot, then calls [`grow::grow`],
//! which does the rest without a cloud in sight:
//!
//! - [`topology`]: find the partition by its label, its disk from the sysfs
//!   parent and its LUKS mapping when sealed, whatever the disk is called
//!   (`nvme0n1` on EC2 Nitro and newer Azure sizes, `sda` on Azure SCSI);
//! - [`gpt`] and [`crc32`]: move the backup GPT to the disk's end and extend
//!   the last partition, as pure functions over bytes;
//! - [`ext4`]: read the superblock, so the filesystem is grown only when it
//!   is smaller than its device;
//! - [`system`]: block-device I/O, the kernel's partition-resize ioctl and
//!   running a program directly, behind traits so every decision is unit
//!   tested against fakes.
//!
//! Each step decides from the disk, not from a marker, so a restart is a
//! no-op and a crash between steps is finished by the next boot. Nothing
//! here logs on its own: the helper passes its kernel-log writer as a
//! [`log::Log`].

pub mod crc32;
pub mod ext4;
pub mod gpt;
pub mod grow;
pub mod log;
pub mod sysfs;
pub mod system;
pub mod topology;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
