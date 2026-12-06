// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The MicroVMs of the `Provider`'s own images: the orphan sweep and the
//! baseline memory they hold (ADR-0168 Decision 5, ADR-0169 Decision 6).
//!
//! # Ownership without tags
//!
//! A MicroVM cannot be tagged, so ownership works one level up: banlieue's
//! images carry the ownership tags, and a `LambdaMicrovmMachine` records the
//! ID `RunMicrovm` returned. The sweep therefore:
//!
//! - lists the images and keeps those tagged `banlieue-provider` = this
//!   `Provider` ([`own_images`]); a hand-published `Template` image, or
//!   another `Provider`'s, is never one of them, so its MicroVMs are never
//!   judged;
//! - lists the MicroVMs of each of those images;
//! - terminates one only when **every** one of these holds
//!   ([`sweep_candidates`]): no `LambdaMicrovmMachine` this provider can see
//!   records its ID (deleting machines included), it is not already ending,
//!   and it started at least [`SWEEP_GRACE`] ago, so a launch whose ID is
//!   not recorded yet is never judged.
//!
//! At most [`MAX_SWEEP_DELETES_PER_PASS`] terminates per pass, and a
//! throttled pass stops with the service's retry hint
//! (`banlieue_cloud::sweep`, ADR-0158 Decision 7).
//!
//! A MicroVM has no namespace tag, so the sweep cannot narrow to one
//! namespace as the EC2 sweep does. It needs none: every machine that runs
//! one of this `Provider`'s images is served by this provider's one process,
//! and the machine listing covers exactly what that process serves (its home
//! namespace, or every namespace behind its selector).
//!
//! # Baseline memory in use
//!
//! `ListMicrovms` names each MicroVM's image and version but not its size,
//! which is a property of the image version (ADR-0168 Decision 8). The
//! capacity read ([`used_baseline_mib`]) asks each distinct version once for
//! its architecture and `minimumMemoryInMiB`. A version that cannot be read
//! (another owner's image, a version deleted since) counts at the largest
//! MicroVM size, on this architecture: an unknown size never inflates the
//! headroom, as an unknown EC2 type uses up its bucket.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use banlieue_api::infrastructure::LAMBDA_MICROVM_SIZES_MIB;
use banlieue_aws::LambdaMicrovmsApi;
use banlieue_aws::lambda_microvms::{Architecture, MicrovmFilter, MicrovmImage, MicrovmItem};
use banlieue_aws::tags::TAG_PROVIDER;
use banlieue_cloud::sweep::{DeleteOutcome, delete_paced, past_grace};
pub use banlieue_cloud::sweep::{
    MAX_SWEEP_DELETES_PER_PASS, SWEEP_GRACE, SWEEP_INTERVAL, SweepReport,
};
use tracing::{debug, info, warn};

/// The retry hint a throttled sweep reports when the service gave none: the
/// client has already retried the call, so the next pass is soon enough.
pub const THROTTLE_HINT: Duration = Duration::ZERO;

/// The largest MicroVM size, MiB: what a MicroVM of an unreadable image
/// version is counted as.
#[must_use]
pub fn largest_size_mib() -> u64 {
    LAMBDA_MICROVM_SIZES_MIB
        .iter()
        .copied()
        .max()
        .map_or(0, u64::from)
}

/// The images tagged `banlieue-provider` = `provider` (`<namespace>.<name>`).
/// An image listed without its tags has them read with `ListTags`; one gone
/// between the list and the read is skipped.
///
/// # Errors
/// The first error of the listing or of a tag read (not-found excepted).
pub async fn own_images(
    api: &dyn LambdaMicrovmsApi,
    provider: &str,
) -> banlieue_aws::Result<Vec<MicrovmImage>> {
    let mut own = Vec::new();
    for mut image in api.list_microvm_images(None).await? {
        if image.tags.is_empty() {
            match api.list_tags(&image.image_arn).await {
                Ok(tags) => image.tags = tags,
                Err(e) if e.is_not_found() => continue,
                Err(e) => return Err(e),
            }
        }
        if image.tags.get(TAG_PROVIDER).map(String::as_str) == Some(provider) {
            own.push(image);
        }
    }
    Ok(own)
}

/// The MicroVMs of `images`, each listed once. An image deleted since it was
/// listed has none.
///
/// # Errors
/// The first listing error (not-found excepted).
pub async fn microvms_of(
    api: &dyn LambdaMicrovmsApi,
    images: &[MicrovmImage],
) -> banlieue_aws::Result<Vec<MicrovmItem>> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut items = Vec::new();
    for image in images {
        let listed = match api
            .list_microvms(&MicrovmFilter::image(&image.image_arn))
            .await
        {
            Ok(listed) => listed,
            Err(e) if e.is_not_found() => continue,
            Err(e) => return Err(e),
        };
        for item in listed {
            if seen.insert(item.microvm_id.clone()) {
                items.push(item);
            }
        }
    }
    Ok(items)
}

/// What the sweep may terminate from `items` (see the module docs), in
/// MicroVM ID order: not ending, not in `recorded`, started at least
/// `grace` before `now`. A MicroVM with no start time is never judged.
#[must_use]
pub fn sweep_candidates<'a>(
    items: &'a [MicrovmItem],
    recorded: &BTreeSet<String>,
    now: jiff::Timestamp,
    grace: Duration,
) -> Vec<&'a MicrovmItem> {
    let mut candidates: Vec<&MicrovmItem> = items
        .iter()
        .filter(|m| !m.state.is_ending())
        .filter(|m| !recorded.contains(&m.microvm_id))
        .filter(|m| past_grace(m.started_at, now, grace))
        .collect();
    candidates.sort_by(|a, b| a.microvm_id.cmp(&b.microvm_id));
    candidates
}

/// One orphan sweep for `provider` (`<namespace>.<name>`).
///
/// `recorded` must be the MicroVM ID of every `LambdaMicrovmMachine` this
/// provider can see, deleting ones included: an ID missing from it reads as
/// an orphan.
///
/// # Errors
/// A listing's error; nothing is terminated then.
pub async fn sweep(
    api: &dyn LambdaMicrovmsApi,
    provider: &str,
    recorded: &BTreeSet<String>,
    now: jiff::Timestamp,
) -> banlieue_aws::Result<SweepReport> {
    let images = own_images(api, provider).await?;
    let items = microvms_of(api, &images).await?;
    let candidates = sweep_candidates(&items, recorded, now, SWEEP_GRACE);
    let report = delete_paced(candidates, |item| async move {
        let id = item.microvm_id.clone();
        let outcome = match api.terminate_microvm(&id).await {
            Ok(()) => {
                info!(
                    microvm_id = %id,
                    image_arn = %item.image_arn,
                    provider,
                    "orphan sweep: terminated a MicroVM no machine records"
                );
                DeleteOutcome::Deleted
            }
            Err(e) if e.is_throttled() => {
                DeleteOutcome::Throttled(e.retry_after().unwrap_or(THROTTLE_HINT))
            }
            Err(e) => {
                warn!(microvm_id = %id, error = %e, "orphan sweep: terminate failed");
                DeleteOutcome::Failed(e.to_string())
            }
        };
        (id, outcome)
    })
    .await;
    Ok(report)
}

/// What one image version says about the MicroVMs that run it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VersionInfo {
    /// Its architectures; empty when it names none.
    pub architectures: Vec<Architecture>,
    /// Its baseline memory, MiB, when it says.
    pub minimum_memory_mib: Option<u32>,
}

/// The baseline memory, MiB, the live MicroVMs of `items` hold on
/// `architecture`: those not ending, each sized by its image version in
/// `versions`. A version missing from `versions`, or without a size, counts
/// at [`largest_size_mib`]; one naming no architecture counts here. Pure.
#[must_use]
pub fn baseline_used_mib(
    items: &[MicrovmItem],
    versions: &BTreeMap<(String, String), VersionInfo>,
    architecture: &Architecture,
) -> u64 {
    items
        .iter()
        .filter(|m| !m.state.is_ending())
        .map(|m| {
            let Some(info) = versions.get(&(m.image_arn.clone(), m.image_version.clone())) else {
                return largest_size_mib();
            };
            if !info.architectures.is_empty() && !info.architectures.contains(architecture) {
                return 0;
            }
            info.minimum_memory_mib
                .map_or_else(largest_size_mib, u64::from)
        })
        .sum()
}

/// The baseline memory, MiB, every live MicroVM in the account holds on
/// `architecture` (ADR-0169 Decision 6): `ListMicrovms`, then each distinct
/// image version read once. A version that cannot be read is left out of
/// the map, so it counts at the largest size.
///
/// # Errors
/// The listing's error, or throttling on a version read.
pub async fn used_baseline_mib(
    api: &dyn LambdaMicrovmsApi,
    architecture: &Architecture,
) -> banlieue_aws::Result<u64> {
    let items: Vec<MicrovmItem> = api
        .list_microvms(&MicrovmFilter::default())
        .await?
        .into_iter()
        .filter(|m| !m.state.is_ending())
        .collect();
    let keys: BTreeSet<(String, String)> = items
        .iter()
        .map(|m| (m.image_arn.clone(), m.image_version.clone()))
        .collect();
    let mut versions = BTreeMap::new();
    for (arn, version) in keys {
        match api.get_microvm_image_version(&arn, &version).await {
            Ok(Some(v)) => {
                versions.insert(
                    (arn, version),
                    VersionInfo {
                        architectures: v.architectures,
                        minimum_memory_mib: v.minimum_memory_mib,
                    },
                );
            }
            Ok(None) => {}
            Err(e) if e.is_throttled() => return Err(e),
            Err(e) => {
                debug!(image_arn = %arn, error = %e, "image version not readable; counted at the largest size");
            }
        }
    }
    Ok(baseline_used_mib(&items, &versions, architecture))
}

#[cfg(test)]
#[path = "microvms_tests.rs"]
mod microvms_tests;
