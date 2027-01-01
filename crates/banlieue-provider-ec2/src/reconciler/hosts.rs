// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Mac Dedicated Hosts of an `ec2` `Provider` (ADR-0196 Decisions 2 to 5).
//!
//! A host belongs to the `Provider`, never to the machine it was first
//! allocated for: it carries the four ownership tags with owner kind
//! [`OWNER_KIND_PROVIDER`] and the `Provider`'s UID. A host is **ours** only
//! when all three of those tags match; a status field is never evidence.
//!
//! What this module decides, from `DescribeHosts` and the host IDs that live
//! `EC2Machine`s name in `status.hostID`:
//!
//! - **held**: every host of ours that is not released, scrubbing included,
//!   plus any host allocated by this process that `DescribeHosts` does not
//!   show yet (EC2 is eventually consistent), so a quick second allocation
//!   cannot overshoot `maxHosts`;
//! - **free**: ours, `available`, empty, and named by no live machine;
//! - **releasable**: free and at least 24 hours past the allocation time AWS
//!   reports. A host whose allocation time EC2 left out is never released by
//!   guesswork; the condition names it.
//!
//! [`acquire`] assigns or allocates a host for one machine under the
//! `Provider`'s lock ([`HostLocks`]), so two machines cannot take one host
//! and the count cannot pass `maxHosts`. It makes sure the `Provider`
//! carries [`EC2_HOSTS_FINALIZER`] before any allocation, from a fresh read,
//! so a host can never bill with nothing left to release it. The machine
//! reconciler (`mac_machine.rs`) calls it and writes `status.hostID`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use banlieue_api::banlieue::{EC2_HOSTS_FINALIZER, MacHostCapacity, Provider};
use banlieue_aws::Ec2Api;
use banlieue_aws::host::{AllocateHostRequest, Host, HostState, allocation_token_for};
use banlieue_aws::tags::{
    OwnershipTags, ResourceTags, TAG_OWNER_KIND, TAG_OWNER_UID, TAG_PROVIDER,
};
use jiff::Timestamp;
use kube::ResourceExt;

use crate::error::{Error, Result};

/// `banlieue-owner-kind` of a host: the `Provider` owns it (ADR-0196
/// Decision 2), unlike an instance, which its `EC2Machine` owns.
pub const OWNER_KIND_PROVIDER: &str = "Provider";

/// How long after the 24-hour mark a release is tried, so a clock a little
/// ahead of AWS's does not ask too early.
pub const RELEASE_MARGIN: std::time::Duration = std::time::Duration::from_secs(60);

/// How long a host handed to a machine counts as assigned before the
/// machine's `status.hostID` shows it. Long enough for the machine reconciler
/// to write its status; short enough that a reconcile that died before the
/// write does not keep a billed host from release for long.
pub const PROMISE_TTL: std::time::Duration = std::time::Duration::from_secs(600);

/// `<namespace>.<name>`: the `banlieue-provider` tag value of `provider`.
#[must_use]
pub fn provider_key(provider: &Provider) -> String {
    format!(
        "{}.{}",
        provider.namespace().unwrap_or_default(),
        provider.name_any()
    )
}

/// The tags on a host `provider` allocates: the four ownership tags (owner
/// kind `Provider`, its UID and namespace) and the `Provider`'s extra tags.
/// No `Name` tag: the runtime IAM policy allows no tag key beyond these.
///
/// # Errors
/// [`Error::Missing`] without a UID; [`Error::Aws`] when an extra tag is
/// refused.
pub fn host_tags(provider: &Provider) -> Result<BTreeMap<String, String>> {
    let uid = provider
        .uid()
        .ok_or(Error::Missing("Provider.metadata.uid"))?;
    let namespace = provider.namespace().unwrap_or_default();
    let extra = provider
        .spec
        .connection
        .ec2
        .as_ref()
        .map(|ec2| ec2.tags.clone())
        .unwrap_or_default();
    Ok(
        OwnershipTags::new(&uid, OWNER_KIND_PROVIDER, &namespace, &provider.name_any())
            .with_owner_namespace(&namespace)
            .resource_tags(None, &extra)?,
    )
}

/// Whether `host` is this `Provider`'s: its provider, owner kind and owner
/// UID tags all match. Pure.
#[must_use]
pub fn is_ours(host: &Host, key: &str, provider_uid: &str) -> bool {
    host.tags.get(TAG_PROVIDER).is_some_and(|v| v == key)
        && host
            .tags
            .get(TAG_OWNER_KIND)
            .is_some_and(|v| v == OWNER_KIND_PROVIDER)
        && host
            .tags
            .get(TAG_OWNER_UID)
            .is_some_and(|v| v == provider_uid)
}

/// The `Provider`'s hosts as one pass sees them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostView {
    /// Our hosts that are not released, sorted by host ID.
    pub hosts: Vec<Host>,
    /// Host IDs that live `EC2Machine`s name in `status.hostID`.
    pub assigned: BTreeSet<String>,
    /// Hosts this process allocated that `DescribeHosts` did not show yet,
    /// host ID to zone.
    pub unseen: BTreeMap<String, String>,
}

impl HostView {
    /// The view of `described` (every host `DescribeHosts` returned for the
    /// `banlieue-provider` tag) for the `Provider` `key` with `uid`, with the
    /// `ledger`'s unexpired promises counted as assigned at `now`. Pure.
    #[must_use]
    pub fn new(
        described: Vec<Host>,
        key: &str,
        uid: &str,
        mut assigned: BTreeSet<String>,
        ledger: &HostLedger,
        now: Timestamp,
    ) -> Self {
        // An allocation stays unseen until EC2 lists it in any state,
        // released included, so a released host is not counted forever.
        let unseen = ledger
            .unseen
            .iter()
            .filter(|(id, _)| !described.iter().any(|h| &h.host_id == *id))
            .map(|(id, zone)| (id.clone(), zone.clone()))
            .collect();
        assigned.extend(ledger.live_promises(now).map(str::to_string));
        let mut hosts: Vec<Host> = described
            .into_iter()
            .filter(|h| is_ours(h, key, uid) && !h.state.is_released())
            .collect();
        hosts.sort_by(|a, b| a.host_id.cmp(&b.host_id));
        Self {
            hosts,
            assigned,
            unseen,
        }
    }

    /// Every host held against `maxHosts`.
    #[must_use]
    pub fn held(&self) -> usize {
        self.hosts.len() + self.unseen.len()
    }

    fn is_free(&self, host: &Host) -> bool {
        host.is_vacant() && !self.assigned.contains(&host.host_id)
    }

    /// The free hosts in `zone`, the most recently allocated first: placing
    /// a machine on the youngest leaves the older ones empty, and they reach
    /// their 24 hours, and their release, sooner.
    #[must_use]
    pub fn free_in(&self, zone: &str) -> Vec<&Host> {
        let mut free: Vec<&Host> = self
            .hosts
            .iter()
            .filter(|h| h.zone_name == zone && self.is_free(h))
            .collect();
        free.sort_by(|a, b| {
            b.allocation_time
                .cmp(&a.allocation_time)
                .then_with(|| a.host_id.cmp(&b.host_id))
        });
        free
    }

    /// Our hosts in `zone` for `instance_type` being scrubbed.
    #[must_use]
    pub fn scrubbing_in(&self, zone: &str, instance_type: &str) -> usize {
        self.hosts
            .iter()
            .filter(|h| {
                h.zone_name == zone && h.state == HostState::Pending && takes_type(h, instance_type)
            })
            .count()
    }

    /// How many hosts are in each state, for the condition and the metric.
    #[must_use]
    pub fn counts(&self) -> HostCounts {
        let mut counts = HostCounts {
            unseen: self.unseen.len(),
            ..HostCounts::default()
        };
        for host in &self.hosts {
            if host.state == HostState::Pending {
                counts.scrubbing += 1;
            } else if host.state != HostState::Available {
                counts.other += 1;
            } else if self.is_free(host) {
                counts.empty += 1;
            } else {
                counts.in_use += 1;
            }
        }
        counts
    }

    /// The hosts to release at `now`, and the next moment another becomes
    /// releasable (24 hours after allocation, plus [`RELEASE_MARGIN`]). A
    /// free host with no allocation time is neither. Pure.
    #[must_use]
    pub fn releasable(&self, now: Timestamp) -> (Vec<String>, Option<Timestamp>) {
        let mut due = Vec::new();
        let mut next: Option<Timestamp> = None;
        for host in self.hosts.iter().filter(|h| self.is_free(h)) {
            let Some(at) = host
                .releasable_at()
                .and_then(|t| t.checked_add(RELEASE_MARGIN).ok())
            else {
                continue;
            };
            if at <= now {
                due.push(host.host_id.clone());
            } else {
                next = Some(next.map_or(at, |n| n.min(at)));
            }
        }
        (due, next)
    }

    /// Free hosts whose allocation time EC2 did not report: never released
    /// by guesswork, so they are named in the condition.
    #[must_use]
    pub fn undated_free(&self) -> Vec<&str> {
        self.hosts
            .iter()
            .filter(|h| self.is_free(h) && h.allocation_time.is_none())
            .map(|h| h.host_id.as_str())
            .collect()
    }

    /// `macHosts` for `zone` (ADR-0196 Decision 5): its free hosts, and how
    /// many more may be allocated in the whole `Provider`, the smaller of the
    /// room under `max_hosts` and the room under `quota`, the account's host
    /// quota when it was read. Hosts other `Provider`s or other tools hold in
    /// the account are not subtracted, so `allocatable` can be higher than
    /// AWS allows; an allocation AWS then refuses is reported on the machine.
    #[must_use]
    pub fn capacity(&self, zone: &str, max_hosts: u32, quota: Option<u32>) -> MacHostCapacity {
        let held = u32::try_from(self.held()).unwrap_or(u32::MAX);
        let room = max_hosts.saturating_sub(held);
        let room = quota.map_or(room, |q| room.min(q.saturating_sub(held)));
        MacHostCapacity {
            free: u32::try_from(self.free_in(zone).len()).unwrap_or(u32::MAX),
            allocatable: room,
        }
    }
}

/// Our hosts by state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostCounts {
    /// `available` with an instance or named by a live machine.
    pub in_use: usize,
    /// `available`, empty and unassigned.
    pub empty: usize,
    /// `pending`: being scrubbed.
    pub scrubbing: usize,
    /// Any other state that still holds a host (`under-assessment`,
    /// `permanent-failure`, `configuring`, one EC2 adds later).
    pub other: usize,
    /// Allocated by this process, not described yet.
    pub unseen: usize,
}

impl HostCounts {
    /// Every host held.
    #[must_use]
    pub fn held(&self) -> usize {
        self.in_use + self.empty + self.scrubbing + self.other + self.unseen
    }
}

/// What [`plan`] decides for one machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Placement {
    /// Use this free host.
    Assign(String),
    /// Allocate a host in the zone.
    Allocate,
    /// At the limit, and a host of ours in the zone is being scrubbed
    /// (`HostScrubbing`).
    AwaitScrub,
    /// At the limit, no host for it free or being scrubbed
    /// (`AwaitingHost`).
    AwaitHost,
}

/// Whether `host` takes `instance_type`. A host EC2 gives no type for is not
/// ruled out: the launch will say.
#[must_use]
pub fn takes_type(host: &Host, instance_type: &str) -> bool {
    host.instance_type.is_empty() || host.instance_type == instance_type
}

/// Where a machine of `instance_type` in `zone` gets its host, under
/// `max_hosts` (ADR-0196 Decision 3). A free host first, never one of
/// another type, which EC2 would refuse (`UnsupportedInstanceTypeOnHost`)
/// each time it was tried; a scrubbing host never delays a machine while
/// there is room for another. Pure.
#[must_use]
pub fn plan(view: &HostView, zone: &str, instance_type: &str, max_hosts: u32) -> Placement {
    let free = view.free_in(zone);
    if let Some(host) = free.iter().find(|h| takes_type(h, instance_type)) {
        return Placement::Assign(host.host_id.clone());
    }
    if view.held() < usize::try_from(max_hosts).unwrap_or(usize::MAX) {
        return Placement::Allocate;
    }
    if view.scrubbing_in(zone, instance_type) > 0 {
        return Placement::AwaitScrub;
    }
    Placement::AwaitHost
}

/// One machine's request for a host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostRequest {
    /// The `EC2Machine`'s UID.
    pub machine_uid: String,
    /// The zone **name** the machine runs in.
    pub zone: String,
    /// The Mac instance type, which is also the host's type.
    pub instance_type: String,
    /// `status.hostAllocationAttempt`, written before this call: a retry
    /// after a lost response repeats it and gets the same host.
    pub attempt: u32,
}

/// What [`acquire`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostOutcome {
    /// A free host was assigned.
    Assigned(String),
    /// A host was allocated (billing starts) and assigned.
    Allocated(String),
    /// At the limit with a host in the zone being scrubbed.
    AwaitingScrub(HostCounts),
    /// At the limit with no host for it free or being scrubbed.
    AwaitingHost(HostCounts),
    /// `maxHosts` is unset or 0: this `Provider` runs no Macs.
    Disabled,
    /// The `Provider` is being deleted: no new host.
    ProviderDeleting,
}

/// Makes sure the `Provider` carries [`EC2_HOSTS_FINALIZER`], from a fresh
/// read, before a host is allocated.
#[async_trait]
pub trait HostsFinalizer: Send + Sync {
    /// Adds the finalizer if it is missing. `Ok(false)` when the `Provider`
    /// is being deleted (or gone), so nothing may be allocated.
    ///
    /// # Errors
    /// The API server's.
    async fn ensure(&self) -> Result<bool>;
}

/// The `Provider`'s finalizer through the API server.
pub struct ProviderFinalizer {
    api: kube::Api<Provider>,
    name: String,
}

impl ProviderFinalizer {
    /// For the `Provider` `name` in `namespace`.
    #[must_use]
    pub fn new(client: kube::Client, namespace: &str, name: &str) -> Self {
        Self {
            api: kube::Api::namespaced(client, namespace),
            name: name.to_string(),
        }
    }
}

#[async_trait]
impl HostsFinalizer for ProviderFinalizer {
    async fn ensure(&self) -> Result<bool> {
        let Some(fresh) = self.api.get_opt(&self.name).await? else {
            return Ok(false);
        };
        if fresh.metadata.deletion_timestamp.is_some() {
            return Ok(false);
        }
        banlieue_provider_sdk::finalizer::ensure_finalizer(&self.api, &fresh, EC2_HOSTS_FINALIZER)
            .await?;
        Ok(true)
    }
}

/// One lock per `Provider`, each guarding that `Provider`'s [`HostLedger`].
/// Held in the leader process; cheap to clone.
#[derive(Clone, Debug, Default)]
pub struct HostLocks {
    inner: Arc<Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<HostLedger>>>>>,
}

/// What this process knows that EC2 and the machines may not show yet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostLedger {
    /// Hosts allocated and not yet described, host ID to zone: counted as
    /// held, so a second allocation cannot pass `maxHosts`.
    pub unseen: BTreeMap<String, String>,
    /// Hosts handed to a machine, host ID to when: counted as assigned for
    /// [`PROMISE_TTL`], so a release pass does not take a host whose
    /// machine has not written `status.hostID` yet.
    pub promised: BTreeMap<String, Timestamp>,
}

impl HostLedger {
    /// Host IDs promised less than [`PROMISE_TTL`] before `now`.
    pub fn live_promises(&self, now: Timestamp) -> impl Iterator<Item = &str> {
        self.promised
            .iter()
            .filter(move |(_, at)| is_live(**at, now))
            .map(|(id, _)| id.as_str())
    }

    /// Records that `host_id` was handed to a machine at `now`.
    pub fn promise(&mut self, host_id: &str, now: Timestamp) {
        self.promised.insert(host_id.to_string(), now);
    }

    /// Keeps only what `view` still needs: the unseen allocations, and the
    /// promises that are live and not yet shown in a machine's status.
    pub fn settle(&mut self, view: &HostView, shown: &BTreeSet<String>, now: Timestamp) {
        self.unseen.clone_from(&view.unseen);
        self.promised
            .retain(|id, at| is_live(*at, now) && !shown.contains(id));
    }
}

fn is_live(at: Timestamp, now: Timestamp) -> bool {
    at.checked_add(PROMISE_TTL).is_ok_and(|end| now < end)
}

impl HostLocks {
    /// The lock for the `Provider` `key`.
    #[must_use]
    pub fn for_provider(&self, key: &str) -> Arc<tokio::sync::Mutex<HostLedger>> {
        let mut map = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.entry(key.to_string()).or_default().clone()
    }
}

/// Our hosts, with `assigned` (every host ID live machines name) and the
/// `ledger`, read at `now`; the ledger keeps only what is still unseen or
/// promised. Call with the `Provider`'s lock held.
///
/// # Errors
/// [`Error::Missing`] without a UID; [`Error::Aws`] when `DescribeHosts`
/// fails.
pub async fn read_view(
    api: &dyn Ec2Api,
    provider: &Provider,
    assigned: BTreeSet<String>,
    ledger: &mut HostLedger,
    now: Timestamp,
) -> Result<HostView> {
    let key = provider_key(provider);
    let uid = provider
        .uid()
        .ok_or(Error::Missing("Provider.metadata.uid"))?;
    let described = api.find_hosts_by_tag(TAG_PROVIDER, &key).await?;
    let view = HostView::new(described, &key, &uid, assigned.clone(), ledger, now);
    ledger.settle(&view, &assigned, now);
    Ok(view)
}

/// Assigns or allocates a host for `request` (ADR-0196 Decision 3), under
/// the `Provider`'s lock. `assigned` is every host ID live `EC2Machine`s
/// name, listed by the caller before the call; the host returned is promised
/// to the machine for [`PROMISE_TTL`], in which its `status.hostID` must be
/// written.
///
/// # Errors
/// [`Error::Aws`] for `DescribeHosts` or `AllocateHosts`, among them
/// `InsufficientCapacity` (no Macs in the zone: re-place, ADR-0173) and
/// `QuotaExceeded`; the finalizer's error.
pub async fn acquire(
    locks: &HostLocks,
    api: &dyn Ec2Api,
    provider: &Provider,
    finalizer: &dyn HostsFinalizer,
    assigned: BTreeSet<String>,
    request: &HostRequest,
    now: Timestamp,
) -> Result<HostOutcome> {
    let max_hosts = provider
        .spec
        .connection
        .ec2
        .as_ref()
        .map_or(0, banlieue_api::banlieue::Ec2Connection::max_hosts);
    if max_hosts == 0 {
        return Ok(HostOutcome::Disabled);
    }
    if provider.metadata.deletion_timestamp.is_some() {
        return Ok(HostOutcome::ProviderDeleting);
    }
    let lock = locks.for_provider(&provider_key(provider));
    let mut ledger = lock.lock().await;
    let view = read_view(api, provider, assigned, &mut ledger, now).await?;
    match plan(&view, &request.zone, &request.instance_type, max_hosts) {
        Placement::Assign(host_id) => {
            ledger.promise(&host_id, now);
            Ok(HostOutcome::Assigned(host_id))
        }
        Placement::AwaitScrub => Ok(HostOutcome::AwaitingScrub(view.counts())),
        Placement::AwaitHost => Ok(HostOutcome::AwaitingHost(view.counts())),
        Placement::Allocate => {
            if !finalizer.ensure().await? {
                return Ok(HostOutcome::ProviderDeleting);
            }
            let call = AllocateHostRequest {
                instance_type: request.instance_type.clone(),
                zone_name: request.zone.clone(),
                client_token: allocation_token_for(
                    &request.machine_uid,
                    &request.zone,
                    request.attempt,
                ),
                tags: host_tags(provider)?,
            };
            let host_id = api.allocate_host(&call).await?;
            ledger.unseen.insert(host_id.clone(), request.zone.clone());
            ledger.promise(&host_id, now);
            Ok(HostOutcome::Allocated(host_id))
        }
    }
}

/// What one release pass did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReleaseReport {
    /// Hosts EC2 said it released.
    pub released: Vec<String>,
    /// Hosts whose release failed, with why; tried again next pass.
    pub failed: Vec<(String, String)>,
    /// When the next host becomes releasable.
    pub next: Option<Timestamp>,
}

/// Releases every host of `view` that is due at `now` (ADR-0196 Decision
/// 4). Call with the `Provider`'s lock held, the view read under it. Only
/// an answer that lists the host as released counts. Never fails the pass:
/// a refused release is reported and tried again.
pub async fn release_due(api: &dyn Ec2Api, view: &HostView, now: Timestamp) -> ReleaseReport {
    let (due, next) = view.releasable(now);
    let mut report = ReleaseReport {
        next,
        ..ReleaseReport::default()
    };
    for host_id in due {
        match api.release_host(&host_id).await {
            Ok(()) => report.released.push(host_id),
            Err(e) => report.failed.push((host_id, e.status_message())),
        }
    }
    report
}

#[cfg(test)]
#[path = "hosts_tests.rs"]
mod hosts_tests;
