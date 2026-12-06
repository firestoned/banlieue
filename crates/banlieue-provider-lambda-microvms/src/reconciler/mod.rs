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
//! - [`image`]: a `VMImage`'s `lambda-microvms` source as one row per
//!   `Provider`, one image per mapped size: a `Template` image read and
//!   recorded, a `BuildContext` published, pruned and finally deleted by
//!   Jobs (ADR-0169 Decision 5).
//! - [`image_plan`]: the pure decisions behind [`image`].
//! - [`publish_job`]: the publish, prune and delete Job's manifest, name,
//!   state and termination message.

pub mod image;
pub mod image_plan;
pub mod machine;
pub mod microvms;
pub mod provider;
pub mod publish_job;
