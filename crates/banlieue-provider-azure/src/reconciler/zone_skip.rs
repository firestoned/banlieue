// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The `Provider`-wide zone skip per size (ADR-0178 Decision 2).
//!
//! When a create is refused for a zone-specific reason
//! (`VMCreated=False`/`ZoneUnavailable`, ADR-0173 Decision 1), the
//! `AzureVirtualMachine` reconciler records the zone and size on
//! `Provider.status.zoneSkips` in the same pass, before the controller can
//! delete the machine to re-place it. The controller then avoids that zone
//! for that size for every new placement, as a preference.
//!
//! The write is `banlieue_cloud::create_retry::publish_zone_skip`, the same
//! on every cloud (ADR-0158 Decision 7). It touches only
//! `status.zoneSkips`: a JSON merge patch carrying the `Provider`'s
//! `resourceVersion`, under its own field manager
//! ([`FIELD_MANAGER_ZONE_SKIPS`]), retried on a conflict. The `Provider`
//! reconciler's server-side apply never names the field, so neither writer
//! removes the other's. A write that still fails is logged and dropped:
//! the machine's own re-placement does not depend on it.

use banlieue_api::banlieue::ZoneRefusal;
use banlieue_api::infrastructure::{AzureVirtualMachineSpec, AzureVirtualMachineStatus};

/// Field manager of the `status.zoneSkips` write
/// (`banlieue_cloud::create_retry::publish_zone_skip`); never the
/// `Provider` reconciler's own.
pub const FIELD_MANAGER_ZONE_SKIPS: &str = "banlieue.io/provider-azure-zone-skips";

/// The refusal `status` records for the zone and size of `spec`, if any:
/// `VMCreated=False` with reason `ZoneUnavailable`, on a machine that never
/// provisioned, at the condition's `lastTransitionTime`. Quota and other
/// create failures are not evidence (ADR-0161 Decision 3).
#[must_use]
pub fn zone_refusal<'a>(
    spec: &'a AzureVirtualMachineSpec,
    status: &AzureVirtualMachineStatus,
) -> Option<ZoneRefusal<'a>> {
    banlieue_cloud::create_retry::zone_refusal(
        &spec.zone,
        &spec.size,
        status.initialization.provisioned,
        &status.conditions,
    )
}

#[cfg(test)]
#[path = "zone_skip_tests.rs"]
mod zone_skip_tests;
