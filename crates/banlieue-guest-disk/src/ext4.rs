// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! How large an ext4 filesystem is, from its superblock.
//!
//! `grow` runs `resize2fs` only when the filesystem is smaller than the
//! device under it, so a restart (or a crash after the partition grew but
//! before the filesystem did) is decided from the disk, not from a marker.
//! Kairos's `COS_PERSISTENT` is ext4. Layout per the kernel's
//! `Documentation/filesystems/ext4/super.rst`.

/// Where the primary superblock starts on the device.
pub const SUPERBLOCK_OFFSET: u64 = 1024;

/// Bytes of the superblock read.
pub const SUPERBLOCK_LEN: usize = 1024;

const OFF_BLOCKS_COUNT_LO: usize = 4;
const OFF_LOG_BLOCK_SIZE: usize = 24;
const OFF_MAGIC: usize = 56;
const OFF_FEATURE_INCOMPAT: usize = 96;
const OFF_BLOCKS_COUNT_HI: usize = 336;

/// `s_magic`.
const EXT4_MAGIC: u16 = 0xEF53;
/// `INCOMPAT_64BIT`: `s_blocks_count_hi` is meaningful.
const INCOMPAT_64BIT: u32 = 0x80;
/// A block is `1024 << s_log_block_size` bytes.
const MIN_BLOCK_SIZE: u64 = 1024;
/// Largest `s_log_block_size` accepted (64 KiB blocks).
const MAX_LOG_BLOCK_SIZE: u32 = 6;
/// Bits in the low half of the block count.
const HALF_BITS: u32 = 32;

const U16_LEN: usize = 2;
const U32_LEN: usize = 4;

/// An ext4 filesystem's size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ext4Size {
    /// Bytes per block.
    pub block_size: u64,
    /// Blocks in the filesystem.
    pub blocks: u64,
}

impl Ext4Size {
    /// The filesystem's size in bytes.
    #[must_use]
    pub fn bytes(self) -> u64 {
        self.blocks.saturating_mul(self.block_size)
    }

    /// The device has room for at least one more block.
    #[must_use]
    pub fn can_grow_into(self, device_bytes: u64) -> bool {
        device_bytes >= self.bytes().saturating_add(self.block_size)
    }
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    let mut a = [0u8; U32_LEN];
    a.copy_from_slice(&b[off..off + U32_LEN]);
    u32::from_le_bytes(a)
}

/// The size recorded in `superblock` (the [`SUPERBLOCK_LEN`] bytes at
/// [`SUPERBLOCK_OFFSET`]), or `None` when it is not ext2/3/4.
#[must_use]
pub fn parse_superblock(superblock: &[u8]) -> Option<Ext4Size> {
    if superblock.len() < SUPERBLOCK_LEN {
        return None;
    }
    let mut magic = [0u8; U16_LEN];
    magic.copy_from_slice(&superblock[OFF_MAGIC..OFF_MAGIC + U16_LEN]);
    if u16::from_le_bytes(magic) != EXT4_MAGIC {
        return None;
    }
    let log = u32_at(superblock, OFF_LOG_BLOCK_SIZE);
    if log > MAX_LOG_BLOCK_SIZE {
        return None;
    }
    let mut blocks = u64::from(u32_at(superblock, OFF_BLOCKS_COUNT_LO));
    if u32_at(superblock, OFF_FEATURE_INCOMPAT) & INCOMPAT_64BIT != 0 {
        blocks |= u64::from(u32_at(superblock, OFF_BLOCKS_COUNT_HI)) << HALF_BITS;
    }
    Some(Ext4Size {
        block_size: MIN_BLOCK_SIZE << log,
        blocks,
    })
}

#[cfg(test)]
#[path = "ext4_tests.rs"]
mod ext4_tests;
