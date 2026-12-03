// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The disk delta at a move's cutover (ADR-0127 Decision 7, amended 2026-12-03), as a pure
//! function.
//!
//! At the start of a move the source reflinks the guest's disk to a clone and streams the clone
//! while the guest runs. At cutover the guest is paused and the disk flushed; then every block
//! the guest wrote since is an extent of the disk no longer shared with the clone, and every
//! range it discarded is a hole in the disk where the clone still has data. Copying the first
//! and punching the second into the destination's copy of the clone gives a byte-identical
//! disk, which the experiments checked against a running guest.
//!
//! Correct only while nothing else reflinks the disk between the clone and cutover: an extent
//! written after the clone and then shared again would read as shared and be skipped. The
//! provider holds one move per machine and takes no snapshot of a machine with a move in
//! flight.

/// One extent of the disk, as FIEMAP reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extent {
    /// Byte offset in the file.
    pub offset: u64,
    /// Length in bytes.
    pub length: u64,
    /// Still shared with the precopy clone (`FIEMAP_EXTENT_SHARED`).
    pub shared: bool,
    /// Allocated but never written (`FIEMAP_EXTENT_UNWRITTEN`): reads as zeros.
    pub unwritten: bool,
}

/// One operation the destination applies to its copy of the precopy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeltaOp {
    /// Send these bytes and write them at the same offset.
    Copy {
        /// Byte offset.
        offset: u64,
        /// Length in bytes.
        length: u64,
    },
    /// Punch a hole here.
    Punch {
        /// Byte offset.
        offset: u64,
        /// Length in bytes.
        length: u64,
    },
}

/// The delta that turns the precopy into the disk.
#[must_use]
pub fn delta(extents: &[Extent], size: u64) -> Vec<DeltaOp> {
    let mut sorted: Vec<Extent> = extents.to_vec();
    sorted.sort_by_key(|e| e.offset);
    let mut ops: Vec<DeltaOp> = Vec::new();
    let mut at = 0;
    for e in sorted {
        let start = e.offset.min(size);
        let end = e.offset.saturating_add(e.length).min(size);
        if start > at {
            push(
                &mut ops,
                DeltaOp::Punch {
                    offset: at,
                    length: start - at,
                },
            );
        }
        if end > start && !e.shared {
            let length = end - start;
            push(
                &mut ops,
                if e.unwritten {
                    DeltaOp::Punch {
                        offset: start,
                        length,
                    }
                } else {
                    DeltaOp::Copy {
                        offset: start,
                        length,
                    }
                },
            );
        }
        at = at.max(end);
    }
    if size > at {
        push(
            &mut ops,
            DeltaOp::Punch {
                offset: at,
                length: size - at,
            },
        );
    }
    ops
}

/// Appends `op`, merged into the last operation when it is of the same kind and adjacent.
fn push(ops: &mut Vec<DeltaOp>, op: DeltaOp) {
    match (ops.last_mut(), op) {
        (
            Some(DeltaOp::Copy { offset, length }),
            DeltaOp::Copy {
                offset: next,
                length: more,
            },
        )
        | (
            Some(DeltaOp::Punch { offset, length }),
            DeltaOp::Punch {
                offset: next,
                length: more,
            },
        ) if *offset + *length == next => *length += more,
        _ => ops.push(op),
    }
}

/// The bytes the delta sends.
#[must_use]
pub fn bytes_to_send(ops: &[DeltaOp]) -> u64 {
    ops.iter()
        .map(|op| match op {
            DeltaOp::Copy { length, .. } => *length,
            DeltaOp::Punch { .. } => 0,
        })
        .sum()
}

#[cfg(test)]
#[path = "delta_tests.rs"]
mod delta_tests;
