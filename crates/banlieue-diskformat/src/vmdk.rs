// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! A stream-optimized VMDK, written as a stream (ADR-0162 Decisions 2 and 9).
//!
//! AWS VM Import reads a stream-optimized VMDK: a sparse disk whose non-zero
//! 64 KiB grains are each deflated and preceded by a marker, so the upload
//! carries roughly the data and not the disk. [`VmdkStream`] wraps a raw disk
//! reader and yields exactly those bytes as a [`Read`], in one pass and
//! without seeking, so a caller can feed them straight into a multipart
//! upload. It holds one grain and the grain table in memory, never the disk.
//!
//! The layout (VMware Virtual Disk Format 5.0, stream-optimized):
//!
//! ```text
//! header (1 sector) | descriptor (20 sectors) | padding to the first grain
//! { grain marker | deflated grain | padding to a sector }*   (non-zero grains)
//! { grain table marker | grain table (4 sectors) }*
//! grain directory marker | grain directory
//! footer marker | footer (the header, now naming the directory)
//! end-of-stream marker
//! ```
//!
//! The header's directory offset is "at the end" ([`GD_AT_END`]): a streaming
//! writer does not know it until the grains are written, so the footer says.
//! An all-zero grain is omitted and its grain-table entry is zero.

use std::io::{self, Read};

use flate2::Compression;
use flate2::write::ZlibEncoder;

use crate::vhd::is_all_zero;

/// Bytes in a sector.
pub const SECTOR_BYTES: usize = 512;
/// Sectors in a grain: 64 KiB, the size VM Import and QEMU both write.
pub const GRAIN_SECTORS: u64 = 128;
/// Bytes in a grain.
pub const GRAIN_BYTES: usize = 65_536;
/// Grain-table entries in one grain table.
pub const GTES_PER_GT: u32 = 512;
/// Sectors the embedded descriptor takes.
pub const DESCRIPTOR_SECTORS: u64 = 20;
/// Sectors before the first grain: the header and descriptor, rounded up to a
/// whole grain.
pub const OVERHEAD_SECTORS: u64 = 128;
/// The directory offset a header carries when the footer holds the real one.
pub const GD_AT_END: u64 = u64::MAX;

/// `KDMV`, little-endian.
const MAGIC: u32 = 0x564d_444b;
/// Version 3: the version that carries compressed grains and markers.
const VERSION: u32 = 3;
/// Valid-newline-test | compressed grains | markers.
const FLAGS: u32 = 0x0003_0001;
/// The deflate compression algorithm.
const COMPRESS_DEFLATE: u16 = 1;
/// The header's line-ending probe bytes.
const LINE_ENDINGS: [u8; 4] = [b'\n', b' ', b'\r', b'\n'];
/// Bytes of padding that end the header.
const HEADER_PAD_BYTES: usize = 433;
/// Bytes of a grain marker: the grain's first sector and its deflated size.
const GRAIN_MARKER_BYTES: usize = 12;
/// What a metadata marker's `type` field says.
const MARKER_EOS: u32 = 0;
const MARKER_GRAIN_TABLE: u32 = 1;
const MARKER_GRAIN_DIRECTORY: u32 = 2;
const MARKER_FOOTER: u32 = 3;
/// Bytes of one grain-table or grain-directory entry.
const ENTRY_BYTES: usize = 4;
/// Sectors a full grain table takes: 512 entries of 4 bytes.
const GT_SECTORS: u64 = 4;
/// A disk's nominal geometry, as the descriptor records it.
const GEOMETRY_HEADS: u64 = 16;
const GEOMETRY_SECTORS: u64 = 63;
const GEOMETRY_MAX_CYLINDERS: u64 = 65_535;
/// The `CID` of a disk with no parent; fixed so the output is reproducible.
const CONTENT_ID: &str = "b4a11e00";
const NO_PARENT_CID: &str = "ffffffff";
/// Longest extent file name the descriptor will carry.
const MAX_NAME_BYTES: usize = 255;

/// What can go wrong laying out a VMDK.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum VmdkError {
    /// A zero-length raw disk: publishing it would register an unbootable
    /// image.
    #[error("the raw disk is empty")]
    Empty,
    /// The disk is too large for 32-bit sector offsets, or its capacity
    /// overflows.
    #[error("the raw disk of {0} bytes is too large for a VMDK")]
    TooLarge(u64),
    /// An extent name the descriptor cannot carry.
    #[error("invalid extent name: {0}")]
    InvalidName(String),
}

/// Where the stream is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Header,
    Grains,
    Trailer,
    Done,
}

/// Reads a raw disk and yields its stream-optimized VMDK.
pub struct VmdkStream<R> {
    raw: R,
    raw_len: u64,
    name: String,
    capacity_sectors: u64,
    grains: u64,
    next_grain: u64,
    /// Bytes ready to hand out, and how many were.
    out: Vec<u8>,
    pos: usize,
    /// Each grain's marker sector, zero when omitted.
    table: Vec<u32>,
    /// Sectors produced so far, including what sits in `out`.
    emitted_sectors: u64,
    phase: Phase,
}

impl<R: Read> VmdkStream<R> {
    /// A stream over `raw`, which must yield exactly `raw_len` bytes, naming
    /// its extent `name` in the descriptor. Reads nothing yet.
    ///
    /// # Errors
    /// [`VmdkError::Empty`] for no bytes, [`VmdkError::TooLarge`] when the
    /// capacity overflows or needs sector offsets past 32 bits,
    /// [`VmdkError::InvalidName`] for an empty, long or quote or
    /// newline-bearing name.
    pub fn new(raw: R, raw_len: u64, name: &str) -> Result<Self, VmdkError> {
        if raw_len == 0 {
            return Err(VmdkError::Empty);
        }
        if name.is_empty()
            || name.len() > MAX_NAME_BYTES
            || name.chars().any(|c| c == '"' || c.is_control())
        {
            return Err(VmdkError::InvalidName(name.to_string()));
        }
        let grain_bytes = GRAIN_BYTES as u64;
        let grains = raw_len.div_ceil(grain_bytes);
        let capacity_sectors = grains
            .checked_mul(GRAIN_SECTORS)
            .ok_or(VmdkError::TooLarge(raw_len))?;
        // A stream's sector offsets are 32-bit: bound the worst case (every
        // grain stored whole, plus its marker) so no entry can overflow.
        let worst_sectors = grains
            .checked_mul(GRAIN_SECTORS + 1)
            .and_then(|s| s.checked_add(OVERHEAD_SECTORS))
            .ok_or(VmdkError::TooLarge(raw_len))?;
        if worst_sectors > u64::from(u32::MAX) {
            return Err(VmdkError::TooLarge(raw_len));
        }
        Ok(Self {
            raw,
            raw_len,
            name: name.to_string(),
            capacity_sectors,
            grains,
            next_grain: 0,
            out: Vec::new(),
            pos: 0,
            table: vec![0; usize::try_from(grains).map_err(|_| VmdkError::TooLarge(raw_len))?],
            emitted_sectors: 0,
            phase: Phase::Header,
        })
    }

    /// The disk's capacity in sectors: the raw length rounded up to a grain.
    #[must_use]
    pub fn capacity_sectors(&self) -> u64 {
        self.capacity_sectors
    }

    /// Fills `out` with the next piece of the stream; leaves it empty only at
    /// the end.
    fn refill(&mut self) -> io::Result<()> {
        self.out.clear();
        self.pos = 0;
        match self.phase {
            Phase::Header => self.emit_header(),
            Phase::Grains => self.emit_grain()?,
            Phase::Trailer => self.emit_trailer(),
            Phase::Done => {}
        }
        Ok(())
    }

    fn emit_header(&mut self) {
        self.out
            .extend_from_slice(&header(self.capacity_sectors, GD_AT_END));
        self.out
            .extend_from_slice(&descriptor(self.capacity_sectors, &self.name));
        self.out
            .resize(usize_of(OVERHEAD_SECTORS) * SECTOR_BYTES, 0);
        self.emitted_sectors = OVERHEAD_SECTORS;
        self.phase = Phase::Grains;
    }

    /// Reads grains until one has data to write, or the disk ends.
    fn emit_grain(&mut self) -> io::Result<()> {
        let mut grain = vec![0u8; GRAIN_BYTES];
        while self.next_grain < self.grains {
            let index = self.next_grain;
            self.next_grain += 1;
            let start = index * GRAIN_BYTES as u64;
            let want = usize::try_from((self.raw_len - start).min(GRAIN_BYTES as u64))
                .unwrap_or(GRAIN_BYTES);
            grain.fill(0);
            self.raw.read_exact(&mut grain[..want]).map_err(|e| {
                if e.kind() == io::ErrorKind::UnexpectedEof {
                    return io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the raw disk ended before its declared length",
                    );
                }
                e
            })?;
            if is_all_zero(&grain) {
                continue;
            }
            let compressed = deflate(&grain)?;
            let marker_sector = self.emitted_sectors;
            self.table[usize_of(index)] = u32::try_from(marker_sector)
                .map_err(|_| io::Error::other("the stream outgrew 32-bit sector offsets"))?;
            self.out
                .extend_from_slice(&(index * GRAIN_SECTORS).to_le_bytes());
            let size = u32::try_from(compressed.len())
                .map_err(|_| io::Error::other("a deflated grain is over 4 GiB"))?;
            self.out.extend_from_slice(&size.to_le_bytes());
            self.out.extend_from_slice(&compressed);
            pad_to_sector(&mut self.out);
            self.emitted_sectors += (self.out.len() / SECTOR_BYTES) as u64;
            return Ok(());
        }
        self.phase = Phase::Trailer;
        self.emit_trailer();
        Ok(())
    }

    /// The grain tables, the grain directory, the footer and the end marker.
    fn emit_trailer(&mut self) {
        let per_table = GTES_PER_GT as usize;
        let tables = self.table.len().div_ceil(per_table);
        let mut directory: Vec<u32> = Vec::with_capacity(tables);
        for chunk in self.table.chunks(per_table) {
            self.out
                .extend_from_slice(&marker(GT_SECTORS, MARKER_GRAIN_TABLE));
            let data_sector = self.emitted_sectors + 1;
            directory.push(u32::try_from(data_sector).unwrap_or(u32::MAX));
            let mut entries = Vec::with_capacity(per_table * ENTRY_BYTES);
            for entry in chunk {
                entries.extend_from_slice(&entry.to_le_bytes());
            }
            entries.resize(per_table * ENTRY_BYTES, 0);
            self.out.extend_from_slice(&entries);
            self.emitted_sectors += 1 + GT_SECTORS;
        }
        let mut gd = Vec::with_capacity(directory.len() * ENTRY_BYTES);
        for entry in &directory {
            gd.extend_from_slice(&entry.to_le_bytes());
        }
        pad_to_sector(&mut gd);
        let gd_sectors = (gd.len() / SECTOR_BYTES) as u64;
        self.out
            .extend_from_slice(&marker(gd_sectors, MARKER_GRAIN_DIRECTORY));
        let gd_sector = self.emitted_sectors + 1;
        self.out.extend_from_slice(&gd);
        self.emitted_sectors += 1 + gd_sectors;
        self.out.extend_from_slice(&marker(1, MARKER_FOOTER));
        self.out
            .extend_from_slice(&header(self.capacity_sectors, gd_sector));
        self.out.extend_from_slice(&marker(0, MARKER_EOS));
        self.phase = Phase::Done;
    }
}

impl<R: Read> Read for VmdkStream<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.pos >= self.out.len() {
            if self.phase == Phase::Done {
                return Ok(0);
            }
            self.refill()?;
        }
        let n = buf.len().min(self.out.len() - self.pos);
        buf[..n].copy_from_slice(&self.out[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// The 512-byte sparse extent header. `gd_offset` is [`GD_AT_END`] in the
/// stream's first sector and the directory's sector in the footer.
fn header(capacity_sectors: u64, gd_offset: u64) -> [u8; SECTOR_BYTES] {
    let mut h = Vec::with_capacity(SECTOR_BYTES);
    h.extend_from_slice(&MAGIC.to_le_bytes());
    h.extend_from_slice(&VERSION.to_le_bytes());
    h.extend_from_slice(&FLAGS.to_le_bytes());
    h.extend_from_slice(&capacity_sectors.to_le_bytes());
    h.extend_from_slice(&GRAIN_SECTORS.to_le_bytes());
    h.extend_from_slice(&1u64.to_le_bytes()); // descriptor offset, in sectors
    h.extend_from_slice(&DESCRIPTOR_SECTORS.to_le_bytes());
    h.extend_from_slice(&GTES_PER_GT.to_le_bytes());
    h.extend_from_slice(&0u64.to_le_bytes()); // no redundant directory
    h.extend_from_slice(&gd_offset.to_le_bytes());
    h.extend_from_slice(&OVERHEAD_SECTORS.to_le_bytes());
    h.push(0); // clean shutdown
    h.extend_from_slice(&LINE_ENDINGS);
    h.extend_from_slice(&COMPRESS_DEFLATE.to_le_bytes());
    h.resize(h.len() + HEADER_PAD_BYTES, 0);
    let mut out = [0u8; SECTOR_BYTES];
    out.copy_from_slice(&h);
    out
}

/// The embedded descriptor, zero-padded to [`DESCRIPTOR_SECTORS`].
fn descriptor(capacity_sectors: u64, name: &str) -> Vec<u8> {
    let cylinders =
        (capacity_sectors / (GEOMETRY_HEADS * GEOMETRY_SECTORS)).clamp(1, GEOMETRY_MAX_CYLINDERS);
    let text = format!(
        "# Disk DescriptorFile\nversion=1\nCID={CONTENT_ID}\nparentCID={NO_PARENT_CID}\n\
         createType=\"streamOptimized\"\n\n# Extent description\n\
         RW {capacity_sectors} SPARSE \"{name}\"\n\n# The Disk Data Base\n#DDB\n\n\
         ddb.virtualHWVersion = \"4\"\nddb.geometry.cylinders = \"{cylinders}\"\n\
         ddb.geometry.heads = \"{GEOMETRY_HEADS}\"\nddb.geometry.sectors = \"{GEOMETRY_SECTORS}\"\n\
         ddb.adapterType = \"ide\"\n"
    );
    let mut bytes = text.into_bytes();
    bytes.resize(usize_of(DESCRIPTOR_SECTORS) * SECTOR_BYTES, 0);
    bytes
}

/// A metadata marker: `val`, a zero size, `kind`, padded to a sector.
fn marker(val: u64, kind: u32) -> [u8; SECTOR_BYTES] {
    let mut m = [0u8; SECTOR_BYTES];
    m[..8].copy_from_slice(&val.to_le_bytes());
    // bytes 8..12: size, zero for a metadata marker.
    m[GRAIN_MARKER_BYTES..GRAIN_MARKER_BYTES + ENTRY_BYTES].copy_from_slice(&kind.to_le_bytes());
    m
}

fn deflate(grain: &[u8]) -> io::Result<Vec<u8>> {
    use std::io::Write;
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(grain)?;
    encoder.finish()
}

fn pad_to_sector(buf: &mut Vec<u8>) {
    let padded = buf.len().div_ceil(SECTOR_BYTES) * SECTOR_BYTES;
    buf.resize(padded, 0);
}

/// A `u64` that is a count of things in memory, as a `usize`.
fn usize_of(n: u64) -> usize {
    usize::try_from(n).unwrap_or(usize::MAX)
}

#[cfg(test)]
#[path = "vmdk_tests.rs"]
mod vmdk_tests;
