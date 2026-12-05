// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Quota as capacity (ADR-0161 Decision 1), the arithmetic every cloud
//! shares.
//!
//! A cloud's capacity is its quota **headroom**: what the account (or
//! subscription) may still create, `limit - used`, never a total. A zone's
//! published `capacity.cpus` is the least headroom over the quota buckets of
//! the sizes usable there, so the scheduler never counts on a bucket the
//! smallest of them could not fill. Reading the quota and mapping a size to
//! its bucket (an EC2 quota code, an Azure family) stay with each cloud.

/// What is left of `limit` once `used` is spent; never below zero.
#[must_use]
pub fn headroom(limit: u64, used: u64) -> u64 {
    limit.saturating_sub(used)
}

/// A zone's published vCPU capacity: the least of `headrooms` (one per
/// usable size's quota bucket), clamped to `u32`. `None` when no bucket's
/// quota is known, so nothing is published rather than a guess.
#[must_use]
pub fn zone_capacity<I>(headrooms: I) -> Option<u32>
where
    I: IntoIterator<Item = u64>,
{
    headrooms
        .into_iter()
        .min()
        .map(|least| u32::try_from(least).unwrap_or(u32::MAX))
}

#[cfg(test)]
#[path = "capacity_tests.rs"]
mod capacity_tests;
