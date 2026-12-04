// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The disk half of a move's stream (ADR-0127 Decision 7): the precopy of the clone, then the
//! delta at cutover, over the link of [`crate::move_link`].
//!
//! Frames, big-endian, one tag byte first:
//!
//! | Tag | Frame | Fields |
//! | --- | --- | --- |
//! | 1 | hello | move id (u16 length, then bytes), disk size (u64) |
//! | 2 | data | offset (u64), length (u32, at most [`MAX_CHUNK`]), the bytes |
//! | 3 | punch | offset (u64), length (u64) |
//! | 4 | precopy done | |
//! | 5 | delta done | |
//! | 6 | taps | count (u8, at most [`MAX_TAPS`]), then per tap: name (u8 length, then bytes), host-side MAC (6 bytes) |
//!
//! Only data is sent: a disk image is mostly holes, and a hole in the precopy stays a hole in the
//! destination's file (the sender walks `SEEK_DATA`/`SEEK_HOLE`). The receiver writes nothing
//! outside the size the hello declared, refuses a chunk larger than [`MAX_CHUNK`], refuses a hello
//! for another move, and treats a stream that ends before its terminator as a failure. The peer
//! is pinned (Decision 10), so these bounds guard against a bug, not a stranger.

use std::fs::File;
use std::os::unix::fs::FileExt;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::delta::DeltaOp;

/// The largest data frame, bytes.
pub const MAX_CHUNK: u64 = 1 << 20;
/// The longest move id a hello may carry.
const MAX_ID: usize = 64;

const TAG_HELLO: u8 = 1;
const TAG_DATA: u8 = 2;
const TAG_PUNCH: u8 = 3;
const TAG_PRECOPY_DONE: u8 = 4;
const TAG_DELTA_DONE: u8 = 5;
const TAG_TAPS: u8 = 6;

/// The most taps a guest's taps frame may name: as many NICs as a guest may have.
pub const MAX_TAPS: usize = 16;

/// A tap's name and its host-side MAC.
pub type TapMac = (String, [u8; 6]);

/// Why a stream failed.
#[derive(Debug, thiserror::Error)]
pub enum StreamError {
    /// The peer broke the protocol.
    #[error("move stream: {0}")]
    Protocol(String),
    /// Reading, writing or the file failed.
    #[error("move stream: {0}")]
    Io(#[from] std::io::Error),
}

type Result<T> = std::result::Result<T, StreamError>;

fn protocol(what: impl Into<String>) -> StreamError {
    StreamError::Protocol(what.into())
}

/// Which part of the stream a [`receive`] ended on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// The precopy is complete.
    Precopy,
    /// The delta is complete, and the file is flushed.
    Delta,
}

/// Sends the hello: which move this is, and the disk's size.
///
/// # Errors
/// A [`StreamError`].
pub async fn send_hello<W: AsyncWrite + Unpin>(w: &mut W, move_id: &str, size: u64) -> Result<()> {
    let id = move_id.as_bytes();
    if id.len() > MAX_ID {
        return Err(protocol("move id too long"));
    }
    w.write_u8(TAG_HELLO).await?;
    #[allow(clippy::cast_possible_truncation)] // bounded by MAX_ID above
    w.write_u16(id.len() as u16).await?;
    w.write_all(id).await?;
    w.write_u64(size).await?;
    w.flush().await?;
    Ok(())
}

/// Reads the hello, refusing one for any move but `move_id`, and returns the disk's size.
///
/// # Errors
/// A [`StreamError`].
pub async fn receive_hello<R: AsyncRead + Unpin>(r: &mut R, move_id: &str) -> Result<u64> {
    if r.read_u8().await? != TAG_HELLO {
        return Err(protocol("expected a hello"));
    }
    let len = usize::from(r.read_u16().await?);
    if len > MAX_ID {
        return Err(protocol("move id too long"));
    }
    let mut id = vec![0u8; len];
    r.read_exact(&mut id).await?;
    if id != move_id.as_bytes() {
        return Err(protocol("the peer is sending another move"));
    }
    Ok(r.read_u64().await?)
}

/// Sends the source's taps and their host-side MACs (after the hello). The destination's VMM
/// restores each tap's MAC from the migrated config and, unprivileged, cannot set it; the
/// destination's provider sets it first.
///
/// # Errors
/// A [`StreamError`]: more than [`MAX_TAPS`] taps, a name that is not an interface name.
pub async fn send_taps<W: AsyncWrite + Unpin>(w: &mut W, taps: &[TapMac]) -> Result<()> {
    if taps.len() > MAX_TAPS {
        return Err(protocol("more taps than a guest may have"));
    }
    if let Some((name, _)) = taps.iter().find(|(n, _)| !crate::sys::valid_ifname(n)) {
        return Err(protocol(format!("{name:?} is not an interface name")));
    }
    write_taps(w, taps).await
}

async fn write_taps<W: AsyncWrite + Unpin>(w: &mut W, taps: &[TapMac]) -> Result<()> {
    w.write_u8(TAG_TAPS).await?;
    w.write_u8(u8::try_from(taps.len()).map_err(|_| protocol("too many taps"))?)
        .await?;
    for (name, mac) in taps {
        w.write_u8(u8::try_from(name.len()).map_err(|_| protocol("tap name too long"))?)
            .await?;
        w.write_all(name.as_bytes()).await?;
        w.write_all(mac).await?;
    }
    w.flush().await?;
    Ok(())
}

/// A taps frame written without the sender's checks, for tests of the receiver's.
#[cfg(test)]
pub(crate) async fn send_frame_taps_unchecked<W: AsyncWrite + Unpin>(
    w: &mut W,
    taps: &[TapMac],
) -> Result<()> {
    write_taps(w, taps).await
}

/// Reads the taps frame, refusing more than [`MAX_TAPS`] and any name that is not an interface
/// name.
///
/// # Errors
/// A [`StreamError`].
pub async fn receive_taps<R: AsyncRead + Unpin>(r: &mut R) -> Result<Vec<TapMac>> {
    if r.read_u8().await? != TAG_TAPS {
        return Err(protocol("expected the taps"));
    }
    let count = usize::from(r.read_u8().await?);
    if count > MAX_TAPS {
        return Err(protocol("more taps than a guest may have"));
    }
    let mut taps = Vec::with_capacity(count);
    for _ in 0..count {
        let len = usize::from(r.read_u8().await?);
        let mut name = vec![0u8; len];
        r.read_exact(&mut name).await?;
        let name = String::from_utf8(name).map_err(|_| protocol("a tap name that is not UTF-8"))?;
        if !crate::sys::valid_ifname(&name) {
            return Err(protocol(format!("{name:?} is not an interface name")));
        }
        let mut mac = [0u8; 6];
        r.read_exact(&mut mac).await?;
        taps.push((name, mac));
    }
    Ok(taps)
}

/// One data frame: `bytes` at `offset`.
pub(crate) async fn send_frame_data<W: AsyncWrite + Unpin>(
    w: &mut W,
    offset: u64,
    bytes: &[u8],
) -> Result<()> {
    let len = u32::try_from(bytes.len()).map_err(|_| protocol("chunk too large"))?;
    w.write_u8(TAG_DATA).await?;
    w.write_u64(offset).await?;
    w.write_u32(len).await?;
    w.write_all(bytes).await?;
    Ok(())
}

/// One punch frame.
pub(crate) async fn send_frame_punch<W: AsyncWrite + Unpin>(
    w: &mut W,
    offset: u64,
    length: u64,
) -> Result<()> {
    w.write_u8(TAG_PUNCH).await?;
    w.write_u64(offset).await?;
    w.write_u64(length).await?;
    Ok(())
}

/// A data frame's header with no payload, for tests of the receiver's bounds.
#[cfg(test)]
pub(crate) async fn send_frame_header_only<W: AsyncWrite + Unpin>(
    w: &mut W,
    offset: u64,
    length: u64,
) -> Result<()> {
    w.write_u8(TAG_DATA).await?;
    w.write_u64(offset).await?;
    w.write_u32(u32::try_from(length).unwrap_or(u32::MAX))
        .await?;
    Ok(())
}

/// Sends `[offset, offset + length)` of `file` as data frames.
async fn send_range<W: AsyncWrite + Unpin>(
    w: &mut W,
    file: &File,
    offset: u64,
    length: u64,
) -> Result<()> {
    let mut at = offset;
    let end = offset + length;
    let mut buf = vec![0u8; usize::try_from(MAX_CHUNK).unwrap_or(1 << 20)];
    while at < end {
        let n = usize::try_from((end - at).min(MAX_CHUNK)).unwrap_or(buf.len());
        file.read_exact_at(&mut buf[..n], at)?;
        send_frame_data(w, at, &buf[..n]).await?;
        at += n as u64;
    }
    Ok(())
}

/// Sends every data range of `file` (the precopy clone), then the precopy terminator. Returns
/// the bytes sent.
///
/// # Errors
/// A [`StreamError`].
pub async fn send_precopy<W: AsyncWrite + Unpin>(w: &mut W, file: &File) -> Result<u64> {
    let len = file.metadata()?.len();
    let mut pos = 0;
    let mut sent = 0;
    while pos < len {
        let data = match rustix::fs::seek(file, rustix::fs::SeekFrom::Data(pos)) {
            Ok(offset) => offset,
            // ENXIO: no data at or after `pos`, only a trailing hole.
            Err(rustix::io::Errno::NXIO) => break,
            Err(e) => return Err(StreamError::Io(e.into())),
        };
        let hole = rustix::fs::seek(file, rustix::fs::SeekFrom::Hole(data))
            .map_err(|e| StreamError::Io(e.into()))?
            .min(len);
        send_range(w, file, data, hole - data).await?;
        sent += hole - data;
        pos = hole;
    }
    w.write_u8(TAG_PRECOPY_DONE).await?;
    w.flush().await?;
    Ok(sent)
}

/// Sends the delta: each copy's bytes from `file` (the paused guest's disk) and each punch,
/// then the delta terminator. Returns the bytes sent.
///
/// # Errors
/// A [`StreamError`].
pub async fn send_delta<W: AsyncWrite + Unpin>(
    w: &mut W,
    file: &File,
    ops: &[DeltaOp],
) -> Result<u64> {
    let mut sent = 0;
    for op in ops {
        match *op {
            DeltaOp::Copy { offset, length } => {
                send_range(w, file, offset, length).await?;
                sent += length;
            }
            DeltaOp::Punch { offset, length } => send_frame_punch(w, offset, length).await?,
        }
    }
    w.write_u8(TAG_DELTA_DONE).await?;
    w.flush().await?;
    Ok(sent)
}

/// The end of `[offset, offset + length)` if it lies within `size`.
fn within(offset: u64, length: u64, size: u64) -> Result<u64> {
    offset
        .checked_add(length)
        .filter(|end| *end <= size)
        .ok_or_else(|| {
            protocol(format!(
                "a write at {offset} of {length} bytes is past the disk"
            ))
        })
}

/// Applies frames to `out` (the destination's disk, `size` bytes) until a terminator: data is
/// written at its offset, punches become holes.
///
/// # Errors
/// A [`StreamError`]: a frame out of bounds, an unknown tag, or a stream that ends first.
pub async fn receive<R: AsyncRead + Unpin>(r: &mut R, out: &File, size: u64) -> Result<End> {
    if out.metadata()?.len() != size {
        out.set_len(size)?;
    }
    let mut buf = Vec::new();
    loop {
        match r.read_u8().await? {
            TAG_DATA => {
                let offset = r.read_u64().await?;
                let length = u64::from(r.read_u32().await?);
                if length > MAX_CHUNK {
                    return Err(protocol("a data frame larger than the limit"));
                }
                within(offset, length, size)?;
                buf.resize(usize::try_from(length).unwrap_or(0), 0);
                r.read_exact(&mut buf).await?;
                out.write_all_at(&buf, offset)?;
            }
            TAG_PUNCH => {
                let offset = r.read_u64().await?;
                let length = r.read_u64().await?;
                within(offset, length, size)?;
                rustix::fs::fallocate(
                    out,
                    rustix::fs::FallocateFlags::PUNCH_HOLE | rustix::fs::FallocateFlags::KEEP_SIZE,
                    offset,
                    length,
                )
                .map_err(|e| StreamError::Io(e.into()))?;
            }
            TAG_PRECOPY_DONE => return Ok(End::Precopy),
            TAG_DELTA_DONE => {
                out.sync_all()?;
                return Ok(End::Delta);
            }
            other => return Err(protocol(format!("unknown frame {other}"))),
        }
    }
}

#[cfg(test)]
#[path = "move_stream_tests.rs"]
mod move_stream_tests;
