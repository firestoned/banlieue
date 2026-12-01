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
//! The write touches only `status.zoneSkips`: a JSON merge patch carrying
//! the `Provider`'s `resourceVersion`, under its own field manager
//! ([`FIELD_MANAGER_ZONE_SKIPS`]), retried on a conflict. The `Provider`
//! reconciler's server-side apply never names the field, so neither writer
//! removes the other's. A write that still fails is logged and dropped:
//! the machine's own re-placement does not depend on it.

use banlieue_api::banlieue::{Provider, ZoneRefusal, ZoneSkip, record_zone_skip};
use banlieue_api::common::allocation::{VM_CREATED, ZONE_UNAVAILABLE};
use banlieue_api::infrastructure::{AzureVirtualMachineSpec, AzureVirtualMachineStatus};
use banlieue_provider_sdk::status::{condition_status, find_condition};
use kube::ResourceExt;
use kube::api::{Api, Patch, PatchParams};
use tracing::{debug, info};

use crate::error::{Error, Result};

/// Field manager of the `status.zoneSkips` write; never the `Provider`
/// reconciler's own.
pub const FIELD_MANAGER_ZONE_SKIPS: &str = "banlieue.io/provider-azure-zone-skips";
/// How many times the write is tried when the `Provider` changed between
/// the read and the write.
pub const MAX_ZONE_SKIP_WRITE_ATTEMPTS: u32 = 3;
/// The API server's status code for a stale `resourceVersion`.
const HTTP_CONFLICT: u16 = 409;

/// The refusal `status` records for the zone and size of `spec`, if any:
/// `VMCreated=False` with reason `ZoneUnavailable`, on a machine that never
/// provisioned, at the condition's `lastTransitionTime`. Quota and other
/// create failures are not evidence (ADR-0161 Decision 3).
#[must_use]
pub fn zone_refusal<'a>(
    spec: &'a AzureVirtualMachineSpec,
    status: &AzureVirtualMachineStatus,
) -> Option<ZoneRefusal<'a>> {
    if status.initialization.provisioned == Some(true) {
        return None;
    }
    if spec.zone.is_empty() || spec.size.is_empty() {
        return None;
    }
    let created = find_condition(&status.conditions, VM_CREATED)?;
    if created.status != condition_status::FALSE || created.reason != ZONE_UNAVAILABLE {
        return None;
    }
    Some(ZoneRefusal {
        zone: &spec.zone,
        size: &spec.size,
        reason: ZONE_UNAVAILABLE,
        at: created.last_transition_time.0,
    })
}

/// The merge patch that replaces `status.zoneSkips` with `skips`, valid only
/// against `resource_version`. An empty list is written as `[]`, which
/// clears it; a merge patch would drop a `null`.
#[must_use]
pub fn zone_skips_patch(skips: &[ZoneSkip], resource_version: &str) -> serde_json::Value {
    serde_json::json!({
        "metadata": { "resourceVersion": resource_version },
        "status": { "zoneSkips": skips },
    })
}

/// Records `refusal` on `provider`'s `status.zoneSkips`. Returns `true` when
/// it wrote, `false` when the list already covered the refusal.
///
/// Starts from `provider` as already read; on a conflict, reads it again
/// and recomputes, at most [`MAX_ZONE_SKIP_WRITE_ATTEMPTS`] times.
///
/// # Errors
/// [`Error::Kube`] when a read or write fails for another reason, or every
/// attempt conflicted.
pub async fn publish_zone_skip(
    api: &Api<Provider>,
    provider: &Provider,
    refusal: &ZoneRefusal<'_>,
) -> Result<bool> {
    let name = provider.name_any();
    let mut current = provider.clone();
    let mut attempt: u32 = 1;
    loop {
        let skips = current
            .status
            .as_ref()
            .map(|s| s.zone_skips.as_slice())
            .unwrap_or_default();
        let Some(next) = record_zone_skip(skips, refusal, jiff::Timestamp::now()) else {
            debug!(
                zone = refusal.zone,
                size = refusal.size,
                "zone skip already recorded"
            );
            return Ok(false);
        };
        let version = current.resource_version().unwrap_or_default();
        let params = PatchParams {
            field_manager: Some(FIELD_MANAGER_ZONE_SKIPS.to_string()),
            ..PatchParams::default()
        };
        match api
            .patch_status(
                &name,
                &params,
                &Patch::Merge(zone_skips_patch(&next, &version)),
            )
            .await
        {
            Ok(_) => {
                info!(
                    zone = refusal.zone,
                    size = refusal.size,
                    "zone skipped for this size on the Provider (ADR-0178)"
                );
                return Ok(true);
            }
            Err(kube::Error::Api(e))
                if e.code == HTTP_CONFLICT && attempt < MAX_ZONE_SKIP_WRITE_ATTEMPTS =>
            {
                attempt += 1;
                current = api.get(&name).await.map_err(Error::from)?;
            }
            Err(e) => return Err(Error::from(e)),
        }
    }
}

#[cfg(test)]
#[path = "zone_skip_tests.rs"]
mod zone_skip_tests;
