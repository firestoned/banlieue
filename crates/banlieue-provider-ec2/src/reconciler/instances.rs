// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The EC2 instances banlieue owns, and the orphan sweep (ADR-0158
//! Decisions 4 to 6).
//!
//! Ownership is the `banlieue-owner-uid` tag and nothing else: an instance
//! ID in a status, a `Name` tag or a zone is never evidence. The machine
//! finalizer and the sweep both terminate through
//! [`Ec2Api::terminate_instance`], which reads "already gone" as success.
//!
//! The sweep is a reconcile over a listed snapshot, run from the `Provider`
//! reconcile on a slow cadence ([`SWEEP_INTERVAL`]). It terminates an
//! instance only when every one of these holds:
//!
//! - it is tagged for **this** `Provider` (`banlieue-provider`);
//! - its `banlieue-owner-kind` is `EC2Machine` (images and snapshots a
//!   `VMImage` owns are another reconciler's);
//! - its `banlieue-owner-uid` is not empty and names no `EC2Machine` in
//!   the listing;
//! - when the listing covers one namespace only (a home-only provider),
//!   its `banlieue-owner-namespace` is that namespace (ADR-0158 Decision 4,
//!   amended 2026-11-25);
//! - it is not already terminating or terminated;
//! - it was launched (or last started) at least [`SWEEP_GRACE`] ago, so a
//!   create in flight is never swept.
//!
//! At most [`MAX_SWEEP_DELETES_PER_PASS`] terminates per pass, and a
//! throttled pass stops. The root volume goes with its instance
//! (`DeleteOnTermination`, ADR-0174 Decision 3). The rules are
//! `banlieue_cloud::sweep`'s, the same on every cloud (ADR-0158 Decision 7):
//! an empty owner tag is never judged.

use std::collections::BTreeSet;
use std::time::Duration;

use banlieue_aws::Ec2Api;
use banlieue_aws::tags::{TAG_OWNER_UID, TAG_PROVIDER, owned_by};
use banlieue_aws::types::Instance;
use banlieue_cloud::sweep::{DeleteOutcome, SweepScope, delete_paced};
pub use banlieue_cloud::sweep::{
    MAX_SWEEP_DELETES_PER_PASS, SWEEP_GRACE, SWEEP_INTERVAL, SweepReport,
};
use tracing::{info, warn};

/// The kind every instance this provider creates is tagged with.
pub const OWNER_KIND: &str = "EC2Machine";
/// The log line of an instance the sweep terminated, with its `instance_id`.
/// `tests/e2e_orphan.rs` reads it.
pub const LOG_SWEPT: &str = "orphan sweep: terminated an instance whose owner is gone";
/// The log line of a sweep pass that ran to its end, whatever it found.
/// `tests/e2e_orphan.rs` reads it.
pub const LOG_SWEEP_FINISHED: &str = "orphan sweep finished";
/// The retry hint a throttled sweep reports: EC2 sends none, and the client
/// has already retried the call with jittered back-off, so the next pass
/// ([`SWEEP_INTERVAL`] later) is soon enough.
pub const THROTTLE_HINT: Duration = Duration::ZERO;

/// The instances in `instances` tagged as owned by the object with `uid`,
/// in instance ID order.
#[must_use]
pub fn owned_instances<'a>(instances: &'a [Instance], uid: &str) -> Vec<&'a Instance> {
    let mut owned: Vec<&Instance> = instances
        .iter()
        .filter(|i| owned_by(&i.tags, uid))
        .collect();
    owned.sort_by(|a, b| a.instance_id.cmp(&b.instance_id));
    owned
}

/// What the sweep may terminate from `instances` (see the module docs and
/// `banlieue_cloud::sweep`), in instance ID order.
///
/// `only_namespace` is `Some(home)` when `live_uids` was listed from one
/// namespace only (a home-only provider): then an instance is a candidate
/// only if its `banlieue-owner-namespace` is that namespace, because a
/// machine in any other namespace is invisible to the listing and its UID
/// would read as an orphan. An instance without the tag is never a
/// candidate then.
#[must_use]
pub fn sweep_candidates<'a>(
    instances: &'a [Instance],
    provider: &str,
    live_uids: &BTreeSet<String>,
    only_namespace: Option<&str>,
    now: jiff::Timestamp,
    grace: Duration,
) -> Vec<&'a Instance> {
    let scope = SweepScope {
        provider,
        owner_kind: OWNER_KIND,
        live_uids,
        only_namespace,
        now,
        grace,
    };
    let mut candidates = banlieue_cloud::sweep::sweep_candidates(instances, &scope);
    candidates.sort_by(|a, b| a.instance_id.cmp(&b.instance_id));
    candidates
}

/// One orphan sweep for `provider` (`<namespace>.<name>`).
///
/// `live_uids` must be the UID of every `EC2Machine` this provider can see,
/// deleting ones included: a UID missing from it reads as an orphan.
/// `only_namespace` limits the sweep to one namespace's instances when
/// `live_uids` came from that namespace alone (see [`sweep_candidates`]).
///
/// # Errors
/// The listing's EC2 error; nothing is terminated then.
pub async fn sweep(
    api: &dyn Ec2Api,
    provider: &str,
    live_uids: &BTreeSet<String>,
    only_namespace: Option<&str>,
    now: jiff::Timestamp,
) -> banlieue_aws::Result<SweepReport> {
    let instances = api.find_instances_by_tag(TAG_PROVIDER, provider).await?;
    let candidates = sweep_candidates(
        &instances,
        provider,
        live_uids,
        only_namespace,
        now,
        SWEEP_GRACE,
    );
    let report = delete_paced(candidates, |instance| async move {
        let id = instance.instance_id.clone();
        let owner = instance
            .tags
            .get(TAG_OWNER_UID)
            .cloned()
            .unwrap_or_default();
        let outcome = match api.terminate_instance(&id).await {
            Ok(_) => {
                info!(
                    instance_id = %id,
                    owner_uid = %owner,
                    owner_kind = OWNER_KIND,
                    provider,
                    "{LOG_SWEPT}"
                );
                DeleteOutcome::Deleted
            }
            Err(e) if e.is_throttled() => DeleteOutcome::Throttled(THROTTLE_HINT),
            Err(e) => {
                warn!(instance_id = %id, error = %e, "orphan sweep: terminate failed");
                DeleteOutcome::Failed(e.to_string())
            }
        };
        (id, outcome)
    })
    .await;
    Ok(report)
}

#[cfg(test)]
#[path = "instances_tests.rs"]
mod instances_tests;
