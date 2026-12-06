// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Controller reconcilers.
//!
//! Phase 1A iteration 3: scheduler, infra builder, status mirror, migration
//! sub-loop, and the main `virtualmachine` reconcile loop.

pub mod address_conflict;
pub mod bootstrap_data;
pub mod claim;
pub mod claim_plan;
pub mod infra;
pub mod lambda_microvm;
pub mod migration;
pub mod move_admission;
pub mod move_plan;
pub mod placement_failure;
pub mod pool;
pub mod pool_plan;
pub mod provider_lookup;
pub mod scheduler;
pub mod status_mirror;
pub mod virtualmachine;
pub mod virtualmachinemove;
pub mod vmimage;
pub mod vsphere_cluster;
