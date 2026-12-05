// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Growing the last GPT partition to the end of a larger disk (ADR-0175
//! Decision 5, finding 5), as pure functions over bytes.
//!
//! An `EC2Machine`'s volume is larger than the published template (ADR-0175
//! Decision 2), so on first boot the GPT's backup header sits in the middle
//! of the disk and the persistent partition ends where the template ended.
//! [`plan`] reads the primary header and partition array, checks both
//! CRC-32s, and returns either [`Plan::Filled`] (nothing to do: the same
//! disk on a restart) or [`Plan::Grow`]: the new primary and backup headers
//! and partition array, with the backup moved to the disk's last sectors and
//! the chosen partition extended to the new last usable sector. Writing it
//! is [`crate::grow`]'s job.
//!
//! Only the **last** partition is grown: when any other partition starts
//! after it, growing would overlap, and the plan is refused.
//! Layout per UEFI 2.10, 5.3.

use thiserror::Error;

use crate::crc32::crc32;

/// `EFI PART`, the header signature.
pub const SIGNATURE: &[u8; 8] = b"EFI PART";

/// The LBA of the primary header.
pub const PRIMARY_HEADER_LBA: u64 = 1;

/// Smallest header the specification allows (revision 1.0).
const MIN_HEADER_SIZE: usize = 92;
/// Smallest partition entry the specification allows.
const MIN_ENTRY_SIZE: usize = 128;
/// The array may not be absurdly large: 128 entries of 128 bytes is the
/// norm; this cap bounds what is read into memory.
pub const MAX_ENTRIES_BYTES: usize = 1024 * 1024;

// Header field offsets.
const OFF_SIGNATURE: usize = 0;
const OFF_HEADER_SIZE: usize = 12;
const OFF_HEADER_CRC: usize = 16;
const OFF_MY_LBA: usize = 24;
const OFF_ALTERNATE_LBA: usize = 32;
const OFF_FIRST_USABLE: usize = 40;
const OFF_LAST_USABLE: usize = 48;
const OFF_ENTRIES_LBA: usize = 72;
const OFF_NUM_ENTRIES: usize = 80;
const OFF_ENTRY_SIZE: usize = 84;
const OFF_ENTRIES_CRC: usize = 88;

// Partition entry field offsets.
const OFF_TYPE_GUID: usize = 0;
const GUID_LEN: usize = 16;
const OFF_FIRST_LBA: usize = 32;
const OFF_LAST_LBA: usize = 40;

// Protective MBR.
/// Bytes of the MBR at the start of LBA 0.
pub const MBR_LEN: usize = 512;
const MBR_ENTRY0: usize = 446;
const MBR_TYPE_OFFSET: usize = 4;
const MBR_SIZE_OFFSET: usize = 12;
const MBR_SIGNATURE_OFFSET: usize = 510;
const MBR_SIGNATURE: [u8; 2] = [0x55, 0xAA];
const MBR_TYPE_PROTECTIVE: u8 = 0xEE;

const U32_LEN: usize = 4;
const U64_LEN: usize = 8;

/// Why a plan was refused. Nothing is written for any of these.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum GptError {
    /// The sector at LBA 1 is not a GPT header.
    #[error("no GPT header (signature)")]
    NotGpt,
    /// A header field is out of range.
    #[error("malformed GPT header: {0}")]
    Malformed(&'static str),
    /// The header's CRC-32 does not match.
    #[error("GPT header CRC mismatch")]
    HeaderCrc,
    /// The partition array's CRC-32 does not match.
    #[error("GPT partition array CRC mismatch")]
    EntriesCrc,
    /// No partition with this number.
    #[error("GPT has no partition {0}")]
    NoSuchPartition(u32),
    /// Another partition starts after this one.
    #[error("partition {0} is not the last partition on the disk")]
    NotLastPartition(u32),
    /// The disk is smaller than the GPT says.
    #[error("the disk is smaller than its GPT")]
    DiskShrank,
}

/// The parts of a primary header the plan needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// `HeaderSize`.
    pub header_size: usize,
    /// `AlternateLBA`: where the backup header is.
    pub alternate_lba: u64,
    /// `FirstUsableLBA`.
    pub first_usable: u64,
    /// `LastUsableLBA`.
    pub last_usable: u64,
    /// `PartitionEntryLBA` (2 in a primary header).
    pub entries_lba: u64,
    /// `NumberOfPartitionEntries`.
    pub num_entries: u32,
    /// `SizeOfPartitionEntry`.
    pub entry_size: u32,
    /// The header bytes as read (`header_size` of them).
    raw: Vec<u8>,
}

impl Header {
    /// Bytes of the partition array.
    #[must_use]
    pub fn entries_len(&self) -> usize {
        self.num_entries as usize * self.entry_size as usize
    }

    /// Sectors the partition array occupies.
    #[must_use]
    pub fn entries_sectors(&self, sector_size: usize) -> u64 {
        self.entries_len().div_ceil(sector_size) as u64
    }
}

fn read_u32(b: &[u8], off: usize) -> u32 {
    let mut a = [0u8; U32_LEN];
    a.copy_from_slice(&b[off..off + U32_LEN]);
    u32::from_le_bytes(a)
}

fn read_u64(b: &[u8], off: usize) -> u64 {
    let mut a = [0u8; U64_LEN];
    a.copy_from_slice(&b[off..off + U64_LEN]);
    u64::from_le_bytes(a)
}

fn put_u32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + U32_LEN].copy_from_slice(&v.to_le_bytes());
}

fn put_u64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + U64_LEN].copy_from_slice(&v.to_le_bytes());
}

/// Parse and check the header in `sector` (LBA 1).
///
/// # Errors
/// [`GptError::NotGpt`], [`GptError::Malformed`] or [`GptError::HeaderCrc`].
pub fn parse_header(sector: &[u8]) -> Result<Header, GptError> {
    if sector.len() < MIN_HEADER_SIZE
        || &sector[OFF_SIGNATURE..OFF_SIGNATURE + SIGNATURE.len()] != SIGNATURE
    {
        return Err(GptError::NotGpt);
    }
    let header_size = read_u32(sector, OFF_HEADER_SIZE) as usize;
    if header_size < MIN_HEADER_SIZE || header_size > sector.len() {
        return Err(GptError::Malformed("header size"));
    }
    let mut raw = sector[..header_size].to_vec();
    let stored_crc = read_u32(&raw, OFF_HEADER_CRC);
    put_u32(&mut raw, OFF_HEADER_CRC, 0);
    if crc32(&raw) != stored_crc {
        return Err(GptError::HeaderCrc);
    }
    put_u32(&mut raw, OFF_HEADER_CRC, stored_crc);
    let header = Header {
        header_size,
        alternate_lba: read_u64(&raw, OFF_ALTERNATE_LBA),
        first_usable: read_u64(&raw, OFF_FIRST_USABLE),
        last_usable: read_u64(&raw, OFF_LAST_USABLE),
        entries_lba: read_u64(&raw, OFF_ENTRIES_LBA),
        num_entries: read_u32(&raw, OFF_NUM_ENTRIES),
        entry_size: read_u32(&raw, OFF_ENTRY_SIZE),
        raw,
    };
    if read_u64(&header.raw, OFF_MY_LBA) != PRIMARY_HEADER_LBA {
        return Err(GptError::Malformed("not the primary header"));
    }
    if (header.entry_size as usize) < MIN_ENTRY_SIZE
        || !(header.entry_size as usize).is_power_of_two()
    {
        return Err(GptError::Malformed("partition entry size"));
    }
    if header.num_entries == 0 || header.entries_len() > MAX_ENTRIES_BYTES {
        return Err(GptError::Malformed("number of partition entries"));
    }
    if header.entries_lba <= PRIMARY_HEADER_LBA || header.first_usable > header.last_usable {
        return Err(GptError::Malformed("LBA ranges"));
    }
    Ok(header)
}

/// One partition's sector range, inclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    /// First LBA.
    pub first: u64,
    /// Last LBA, inclusive.
    pub last: u64,
}

impl Extent {
    /// Its size in bytes.
    #[must_use]
    pub fn bytes(self, sector_size: usize) -> u64 {
        (self.last - self.first + 1) * sector_size as u64
    }
}

/// The new GPT for a grown partition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grown {
    /// The primary header sector, written at LBA 1.
    pub primary_header: Vec<u8>,
    /// The partition array (padded to whole sectors), written at the
    /// primary's `entries_lba` and at [`Grown::backup_entries_lba`].
    pub entries: Vec<u8>,
    /// The primary partition array's LBA.
    pub primary_entries_lba: u64,
    /// The backup header sector, written at [`Grown::backup_header_lba`].
    pub backup_header: Vec<u8>,
    /// The disk's last LBA.
    pub backup_header_lba: u64,
    /// Where the backup array goes, just before the backup header.
    pub backup_entries_lba: u64,
    /// The partition before.
    pub before: Extent,
    /// The partition after.
    pub after: Extent,
}

/// What [`plan`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// The GPT already fills the disk and the partition ends at its last
    /// usable sector: nothing to write.
    Filled(Extent),
    /// Write this.
    Grow(Box<Grown>),
}

fn entry(entries: &[u8], entry_size: usize, index: usize) -> &[u8] {
    &entries[index * entry_size..(index + 1) * entry_size]
}

fn is_used(e: &[u8]) -> bool {
    e[OFF_TYPE_GUID..OFF_TYPE_GUID + GUID_LEN]
        .iter()
        .any(|b| *b != 0)
}

fn extent(e: &[u8]) -> Extent {
    Extent {
        first: read_u64(e, OFF_FIRST_LBA),
        last: read_u64(e, OFF_LAST_LBA),
    }
}

/// A header sector: `raw` with the fields set, the CRC recomputed, and the
/// rest of the sector zero.
fn header_sector(
    raw: &[u8],
    sector_size: usize,
    my_lba: u64,
    alternate_lba: u64,
    last_usable: u64,
    entries_lba: u64,
    entries_crc: u32,
) -> Vec<u8> {
    let mut h = raw.to_vec();
    put_u64(&mut h, OFF_MY_LBA, my_lba);
    put_u64(&mut h, OFF_ALTERNATE_LBA, alternate_lba);
    put_u64(&mut h, OFF_LAST_USABLE, last_usable);
    put_u64(&mut h, OFF_ENTRIES_LBA, entries_lba);
    put_u32(&mut h, OFF_ENTRIES_CRC, entries_crc);
    put_u32(&mut h, OFF_HEADER_CRC, 0);
    let crc = crc32(&h);
    put_u32(&mut h, OFF_HEADER_CRC, crc);
    h.resize(sector_size, 0);
    h
}

/// Plan growing partition `number` (1-based) to the end of a disk of
/// `disk_sectors` sectors of `sector_size` bytes.
///
/// `primary` is the sector at LBA 1, `entries` the partition array as read
/// from the header's `entries_lba` (at least [`Header::entries_len`] bytes).
///
/// # Errors
/// [`GptError`]: a header or array that does not check out, a missing
/// partition, one that is not last, or a disk smaller than its GPT.
pub fn plan(
    primary: &[u8],
    entries: &[u8],
    sector_size: usize,
    disk_sectors: u64,
    number: u32,
) -> Result<Plan, GptError> {
    let header = parse_header(primary)?;
    let len = header.entries_len();
    if entries.len() < len {
        return Err(GptError::Malformed(
            "partition array shorter than the header says",
        ));
    }
    let entries = &entries[..len];
    if crc32(entries) != read_u32(&header.raw, OFF_ENTRIES_CRC) {
        return Err(GptError::EntriesCrc);
    }
    let entry_size = header.entry_size as usize;
    let index = (number as usize)
        .checked_sub(1)
        .filter(|i| *i < header.num_entries as usize)
        .ok_or(GptError::NoSuchPartition(number))?;
    let target = entry(entries, entry_size, index);
    if !is_used(target) {
        return Err(GptError::NoSuchPartition(number));
    }
    let before = extent(target);
    let others_after = (0..header.num_entries as usize)
        .filter(|i| *i != index)
        .map(|i| entry(entries, entry_size, i))
        .any(|e| is_used(e) && extent(e).first > before.last);
    if others_after {
        return Err(GptError::NotLastPartition(number));
    }

    let entries_sectors = header.entries_sectors(sector_size);
    let backup_header_lba = disk_sectors.checked_sub(1).ok_or(GptError::DiskShrank)?;
    // Backup array, then the backup header, at the very end.
    let backup_entries_lba = backup_header_lba
        .checked_sub(entries_sectors)
        .ok_or(GptError::DiskShrank)?;
    let last_usable = backup_entries_lba
        .checked_sub(1)
        .ok_or(GptError::DiskShrank)?;
    if header.alternate_lba > backup_header_lba || before.last > last_usable {
        return Err(GptError::DiskShrank);
    }
    if header.alternate_lba == backup_header_lba
        && header.last_usable == last_usable
        && before.last == last_usable
    {
        return Ok(Plan::Filled(before));
    }

    let after = Extent {
        first: before.first,
        last: last_usable,
    };
    let mut new_entries = entries.to_vec();
    put_u64(
        &mut new_entries[index * entry_size..(index + 1) * entry_size],
        OFF_LAST_LBA,
        after.last,
    );
    let entries_crc = crc32(&new_entries);
    new_entries.resize(entries_sectors as usize * sector_size, 0);

    let primary_header = header_sector(
        &header.raw,
        sector_size,
        PRIMARY_HEADER_LBA,
        backup_header_lba,
        last_usable,
        header.entries_lba,
        entries_crc,
    );
    let backup_header = header_sector(
        &header.raw,
        sector_size,
        backup_header_lba,
        PRIMARY_HEADER_LBA,
        last_usable,
        backup_entries_lba,
        entries_crc,
    );
    Ok(Plan::Grow(Box::new(Grown {
        primary_header,
        entries: new_entries,
        primary_entries_lba: header.entries_lba,
        backup_header,
        backup_header_lba,
        backup_entries_lba,
        before,
        after,
    })))
}

/// The protective MBR (the first [`MBR_LEN`] bytes of LBA 0) with its
/// `0xEE` entry's size set to cover a disk of `disk_sectors` sectors, or
/// `None` when it already does or is not a protective MBR (then it is left
/// alone).
#[must_use]
pub fn protective_mbr_update(mbr: &[u8], disk_sectors: u64) -> Option<Vec<u8>> {
    if mbr.len() < MBR_LEN
        || mbr[MBR_SIGNATURE_OFFSET..MBR_SIGNATURE_OFFSET + MBR_SIGNATURE.len()] != MBR_SIGNATURE
        || mbr[MBR_ENTRY0 + MBR_TYPE_OFFSET] != MBR_TYPE_PROTECTIVE
    {
        return None;
    }
    let want = u32::try_from(disk_sectors.saturating_sub(1)).unwrap_or(u32::MAX);
    let size_at = MBR_ENTRY0 + MBR_SIZE_OFFSET;
    if read_u32(mbr, size_at) == want {
        return None;
    }
    let mut out = mbr[..MBR_LEN].to_vec();
    put_u32(&mut out, size_at, want);
    Some(out)
}

#[cfg(test)]
#[path = "gpt_tests.rs"]
mod gpt_tests;
