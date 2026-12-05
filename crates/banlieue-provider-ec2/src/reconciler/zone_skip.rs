// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The `Provider`-wide zone skip per instance type (ADR-0178 Decision 2,
//! wired for EC2 by ADR-0158 Decision 7).
//!
//! When `RunInstances` is refused for a zone-specific reason
//! (`InsufficientInstanceCapacity`, or the type not offered in the zone:
//! `VMCreated=False`/`ZoneUnavailable`), the `EC2Machine` reconciler records
//! the zone and instance type on `Provider.status.zoneSkips` in the same
//! pass, before the controller can delete the machine to re-place it. The
//! controller then avoids that zone for that type for every new placement,
//! as a preference, exactly as on Azure.
//!
//! The write is `banlieue_cloud::create_retry::publish_zone_skip`: a JSON
//! merge patch of `status.zoneSkips` alone, carrying the `Provider`'s
//! `resourceVersion`, under [`FIELD_MANAGER_ZONE_SKIPS`], retried on a
//! conflict. The `Provider` reconciler's server-side apply never names the
//! field ([`super::provider::compute_status`] and
//! [`super::provider::throttled_status`] leave it empty), so neither writer
//! removes the other's. A write that still fails is logged and dropped: the
//! machine's own re-placement does not depend on it.

use banlieue_api::banlieue::ZoneRefusal;
use banlieue_api::infrastructure::{EC2MachineSpec, EC2MachineStatus};

/// Field manager of the `status.zoneSkips` write; never the `Provider`
/// reconciler's own.
pub const FIELD_MANAGER_ZONE_SKIPS: &str = "banlieue.io/provider-ec2-zone-skips";

/// The refusal `status` records for the zone and instance type of `spec`,
/// if any: `VMCreated=False` with reason `ZoneUnavailable`, on a machine
/// that never provisioned. Quota and other create failures are not
/// evidence (ADR-0161 Decision 3).
#[must_use]
pub fn zone_refusal<'a>(
    spec: &'a EC2MachineSpec,
    status: &EC2MachineStatus,
) -> Option<ZoneRefusal<'a>> {
    banlieue_cloud::create_retry::zone_refusal(
        &spec.zone,
        &spec.instance_type,
        status.initialization.provisioned,
        &status.conditions,
    )
}

#[cfg(test)]
#[path = "zone_skip_tests.rs"]
mod zone_skip_tests;
