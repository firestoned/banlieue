// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Lambda MicroVMs provider reconcilers.
//!
//! - [`machine`]: a scheduled VM becomes one MicroVM (ADR-0169 Decision 3).
//! - [`provider`]: the region as the `Provider`'s one failure domain, the
//!   baseline-memory quota headroom as its capacity, the class checks, and
//!   the orphan sweep's trigger (ADR-0169 Decisions 1 and 6).
//! - [`microvms`]: the `Provider`'s own images (found by their ownership
//!   tags), the MicroVMs that run them, the orphan sweep, and the baseline
//!   memory every live MicroVM holds.
//!
//! There is no `VMImage` reconciler yet: publishing a build context into a
//! MicroVM image (the publish Job, ADR-0169 Decision 5) is roadmap 25 phase
//! E and lands as its own module here (`image`, with `publish_job`), beside
//! these, without changing them. Until then a `lambda-microvms` row on a
//! `VMImage` is not written by this provider.

pub mod machine;
pub mod microvms;
pub mod provider;
