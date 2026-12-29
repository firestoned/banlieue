// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `VirtualMachinePool` reconciler (roadmap 17, ADR-0046).
//!
//! Thin on purpose: gather a snapshot, call [`super::pool_plan::plan`], apply
//! it, publish counts. Every decision lives in `pool_plan.rs`; every helper
//! below that does not touch the API server is pure and unit-testable.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use banlieue_api::banlieue::NetworkInterfaceOverride;
use banlieue_api::banlieue::{
    LABEL_CLAIM, LABEL_POOL, LABEL_POOL_IMAGE_REVISION, MAX_POOL_FAILURE_DOMAINS, PoolAddressing,
    PoolFailureDomain, PoolReadiness, VMClass, VMImage, VirtualMachine, VirtualMachinePool,
    VirtualMachinePoolStatus, pool_condition_reasons, pool_condition_types,
};
use banlieue_api::common::{StaticIpamConfig, condition_types};
use banlieue_api::infrastructure::LambdaMicrovmTerminationReason;
use banlieue_provider_sdk::{
    reconciler::{REQUEUE_DEFAULT_SECS, REQUEUE_LONG_SECS, requeue_long, requeue_on_error},
    ssa::{apply_status, delete_ignoring_404},
    status::{condition_status, set_condition},
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, OwnerReference};
use k8s_openapi::jiff::Timestamp;
use kube::{
    Resource, ResourceExt,
    api::{Api, DeleteParams, ListParams, ObjectMeta, PostParams},
    runtime::{controller::Action, reflector::ObjectRef},
};
use tracing::{info, warn};

use super::pool_plan::{
    AddressRange, MemberPhase, MemberView, NewMember, PoolInputs, next_lifetime_check_secs, plan,
};
use super::provider_lookup::{candidate_providers, placement_peers};
use super::scheduler::domain_verdicts;
use crate::context::Context;
use crate::error::{Error, Result};

const FIELD_MANAGER: &str = "banlieue.io/pool-controller";

/// The pool a member event belongs to, by the member's `LABEL_POOL`.
///
/// Not by owner: binding re-parents a member from its pool to the claim
/// (ADR-0047 Decision 3), after which an owner-based watch tells only the
/// claim. The pool must hear it too — it is now a member short — and the
/// label stays on a claimed member.
#[must_use]
pub fn pool_for_member(vm: &VirtualMachine) -> Option<ObjectRef<VirtualMachinePool>> {
    let pool = vm.labels().get(LABEL_POOL)?;
    let r = ObjectRef::new(pool);
    Some(match vm.namespace() {
        Some(ns) => r.within(&ns),
        None => r,
    })
}

pub async fn reconcile(pool: Arc<VirtualMachinePool>, ctx: Arc<Context>) -> Result<Action> {
    let namespace = pool.namespace().ok_or(Error::Missing("namespace"))?;
    if let Some(action) = ctx.skip_unserved(&namespace, pool.metadata.deletion_timestamp.is_some())
    {
        return Ok(action);
    }
    let name = pool.name_any();
    let generation = pool.metadata.generation.unwrap_or(0);

    // A pool being deleted takes its unclaimed members with it through
    // ownerReferences + background GC. Claimed members are re-parented to
    // their claim at bind time (see claim.rs), so they survive the pool.
    if pool.metadata.deletion_timestamp.is_some() {
        return Ok(requeue_long());
    }

    let vm_api: Api<VirtualMachine> = Api::namespaced(ctx.client.clone(), &namespace);
    let image_api: Api<VMImage> = Api::all(ctx.client.clone());

    let image = image_api
        .get(&pool.spec.template.spec.image_ref.name)
        .await?;
    let revision = image_revision(&image);

    let members = vm_api
        .list(&ListParams::default().labels(&format!("{LABEL_POOL}={name}")))
        .await?
        .items;

    let now = Timestamp::now();
    let views: Vec<MemberView> = members
        .iter()
        .map(|vm| member_view(vm, pool.spec.readiness, now))
        .collect();

    let inputs = match pool_inputs(&pool, &revision) {
        Ok(i) => i,
        Err(msg) => {
            warn!(pool = %name, %msg, "invalid pool addressing");
            let existing = existing_conditions(&pool);
            publish(
                &ctx,
                &namespace,
                &name,
                generation,
                &pool,
                existing,
                &views,
                &revision,
                Some((pool_condition_reasons::ADDRESS_RANGE_EXHAUSTED, msg)),
                Err("spec.addressing is invalid".to_string()),
            )
            .await?;
            return Ok(requeue_long());
        }
    };

    let decided = plan(&inputs, &views);

    for (member, reason) in &decided.delete {
        info!(pool = %name, %member, reason = reason.as_str(), failure = reason.is_failure(), "deleting pool member");
        delete_ignoring_404(&vm_api, member, &DeleteParams::background()).await?;
        ctx.pool_metrics.record_removal(*reason);
    }

    for new in &decided.create {
        let vm = build_member(&pool, &revision, new)?;
        info!(pool = %name, address = ?new.address, "creating pool member");
        vm_api.create(&PostParams::default(), &vm).await?;
    }

    // ADR-0046 Decision 3: a pool waiting on a condition nothing publishes
    // must say so. Checked before the capacity reasons because it explains
    // an empty pool, where those two would not fire at all.
    let member_conditions: Vec<Vec<Condition>> = members
        .iter()
        .map(|m| {
            m.status
                .as_ref()
                .map(|st| st.conditions.clone())
                .unwrap_or_default()
        })
        .collect();
    let want = readiness_condition_type(pool.spec.readiness);
    let blocked = if readiness_signal_absent(want, &member_conditions) {
        Some((
            pool_condition_reasons::READINESS_SIGNAL_ABSENT,
            format!(
                "no member has published the {want:?} condition; \
                 spec.readiness selects a signal nothing is setting"
            ),
        ))
    } else if decided.blocked_on_addresses > 0 {
        Some((
            pool_condition_reasons::ADDRESS_RANGE_EXHAUSTED,
            format!(
                "{} member(s) not created: address range exhausted",
                decided.blocked_on_addresses
            ),
        ))
    } else if decided.blocked_on_capacity > 0 {
        Some((
            pool_condition_reasons::MAX_REPLICAS_REACHED,
            format!(
                "{} member(s) not created: maxReplicas reached",
                decided.blocked_on_capacity
            ),
        ))
    } else {
        None
    };
    // ADR-0182: which selected failure domains a new member could not use.
    // After the creates and deletes, and never fatal to them (Decision 5).
    let domains = evaluate_domains(&ctx, &pool, &namespace, &revision, &image).await;
    if let Err(e) = &domains {
        warn!(pool = %name, error = %e, "failure domains not evaluated");
    }
    let existing = existing_conditions(&pool);
    publish(
        &ctx, &namespace, &name, generation, &pool, existing, &views, &revision, blocked, domains,
    )
    .await?;

    // Member Ready transitions arrive through the member watch; the
    // periodic requeue exists for the time-based rules (provisioning
    // timeout, idle expiry, a member's remaining life crossing
    // `minRemainingLifetimeSeconds`) that no watch event announces.
    let changed = !(decided.create.is_empty() && decided.delete.is_empty());
    Ok(Action::requeue(Duration::from_secs(requeue_secs(
        changed,
        next_lifetime_check_secs(&inputs, &views),
    ))))
}

/// Seconds until the pool reconciles again: the default interval after a
/// pass that changed something, the long one otherwise, and never later than
/// the next time a member's remaining life crosses the pool's threshold
/// (ADR-0169 Decision 8). Pure.
#[must_use]
pub fn requeue_secs(changed: bool, next_lifetime_check: Option<u64>) -> u64 {
    let base = if changed {
        REQUEUE_DEFAULT_SECS
    } else {
        REQUEUE_LONG_SECS
    };
    next_lifetime_check.map_or(base, |secs| base.min(secs))
}

/// Whether `vm`'s machine ended because it reached its maximum lifetime.
///
/// The status mirror reports a machine that ended for good with its
/// termination reason on `Ready`, `False` (ADR-0169 Decision 2); the
/// aggregate `Ready` carries no such reason otherwise, so the pair is
/// unambiguous.
#[must_use]
pub fn machine_expired(vm: &VirtualMachine) -> bool {
    vm.status.as_ref().is_some_and(|s| {
        s.conditions.iter().any(|c| {
            c.type_ == condition_types::READY
                && c.status == condition_status::FALSE
                && c.reason == LambdaMicrovmTerminationReason::Expired.as_str()
        })
    })
}

/// Whether `vm`'s guest reported its Nitro Enclave stopped: the status
/// mirror carries the provider's `EnclaveRunning` condition, `False` once
/// the guest's console says the enclave stopped (ADR-0197 Decision 3).
/// `false` while it runs and for a member that reports no enclave.
#[must_use]
pub fn enclave_stopped(vm: &VirtualMachine) -> bool {
    vm.status.as_ref().is_some_and(|s| {
        s.conditions.iter().any(|c| {
            c.type_ == condition_types::ENCLAVE_RUNNING && c.status == condition_status::FALSE
        })
    })
}

/// Reason for the `Warm` condition.
///
/// `Filling` is the normal not-yet-warm reason and says the pool is making
/// progress. When the readiness signal is one nothing publishes, it is not:
/// the pool will never warm, and reporting `Filling` buries the diagnosis
/// under a reason that means the opposite. `Warm` is the condition an
/// operator reads to decide whether a pool is usable, so the cause belongs
/// there and not only on `Capacity` (ADR-0046 Decision 3).
#[must_use]
pub fn warm_reason(warm: bool, blocked_reason: Option<&'static str>) -> &'static str {
    if warm {
        return pool_condition_reasons::WARM;
    }
    match blocked_reason {
        Some(r) if r == pool_condition_reasons::READINESS_SIGNAL_ABSENT => r,
        _ => pool_condition_reasons::FILLING,
    }
}

/// The Kubernetes condition type a `readiness` value selects.
///
/// The enum's own wire form is that name (ADR-0046), so this is a mapping
/// rather than a translation — kept as a function so the one place that
/// needs `GuestReady` as a string is findable when ADR-0043 adds the
/// constant.
#[must_use]
pub fn readiness_condition_type(readiness: PoolReadiness) -> &'static str {
    match readiness {
        PoolReadiness::GuestReady => "GuestReady",
        PoolReadiness::InfrastructureReady => condition_types::INFRASTRUCTURE_READY,
    }
}

/// Whether **no** member has ever published the condition the pool is
/// waiting on (ADR-0046 Decision 3).
///
/// This is what makes `readiness` being required safe rather than merely
/// strict. A pool set to `GuestReady` before ADR-0043 exists waits forever
/// for a condition nothing publishes, and without this it reports zero warm
/// members and no error — indistinguishable from a slow install.
///
/// Two things are deliberately *not* absent:
/// - the condition present but `False` — that is a member coming up, the
///   normal state of a filling pool;
/// - a pool with no members at all — every pool starts there, and firing on
///   it would teach operators to ignore the condition.
#[must_use]
pub fn readiness_signal_absent(condition_type: &str, member_conditions: &[Vec<Condition>]) -> bool {
    if member_conditions.is_empty() {
        return false;
    }
    !member_conditions
        .iter()
        .any(|cs| cs.iter().any(|c| c.type_ == condition_type))
}

/// Most excluded domains named in the `Spread` condition's message; the
/// rest are counted (ADR-0182 Decision 3).
const MAX_SPREAD_MESSAGE_DOMAINS: usize = 5;

/// `(status, reason, message)` of the `Spread` condition (ADR-0182
/// Decision 3), from the evaluated failure domains, or from why they could
/// not be evaluated.
///
/// # Arguments
/// * `domains` - every failure domain the template selects, or the error
///   that stopped the evaluation.
///
/// # Returns
/// `True`/`AllDomainsSchedulable` when every selected domain could take a
/// new member, `False`/`DomainsExcluded` naming up to five that could not,
/// `False`/`NoDomainSelected` when nothing is selected, and
/// `Unknown`/`NotEvaluated` on an error.
#[must_use]
pub fn spread_condition(
    domains: std::result::Result<&[PoolFailureDomain], &str>,
) -> (&'static str, &'static str, String) {
    let domains = match domains {
        Ok(d) => d,
        Err(e) => {
            return (
                condition_status::UNKNOWN,
                pool_condition_reasons::NOT_EVALUATED,
                format!("failure domains not evaluated: {e}"),
            );
        }
    };
    if domains.is_empty() {
        return (
            condition_status::FALSE,
            pool_condition_reasons::NO_DOMAIN_SELECTED,
            "the template's placement selects no failure domain".to_string(),
        );
    }
    let excluded: Vec<&PoolFailureDomain> = domains.iter().filter(|d| !d.schedulable).collect();
    if excluded.is_empty() {
        return (
            condition_status::TRUE,
            pool_condition_reasons::ALL_DOMAINS_SCHEDULABLE,
            format!(
                "{n}/{n} failure domain(s) can take a new member",
                n = domains.len()
            ),
        );
    }
    let named: Vec<String> = excluded
        .iter()
        .take(MAX_SPREAD_MESSAGE_DOMAINS)
        .map(|d| {
            format!(
                "{}/{}: {}",
                d.provider,
                d.name,
                d.message.as_deref().unwrap_or("not schedulable")
            )
        })
        .collect();
    let mut message = format!(
        "{}/{} failure domain(s) cannot take a new member: {}",
        excluded.len(),
        domains.len(),
        named.join("; ")
    );
    if excluded.len() > MAX_SPREAD_MESSAGE_DOMAINS {
        message.push_str(&format!(
            "; and {} more",
            excluded.len() - MAX_SPREAD_MESSAGE_DOMAINS
        ));
    }
    (
        condition_status::FALSE,
        pool_condition_reasons::DOMAINS_EXCLUDED,
        message,
    )
}

/// The first [`MAX_POOL_FAILURE_DOMAINS`] of `domains`, which arrive sorted:
/// the status stays bounded on a large topology (ADR-0182 Decision 2).
#[must_use]
pub fn capped_failure_domains(mut domains: Vec<PoolFailureDomain>) -> Vec<PoolFailureDomain> {
    domains.truncate(MAX_POOL_FAILURE_DOMAINS);
    domains
}

/// Ask the scheduler, one failure domain at a time, whether a member built
/// from `pool`'s template would be placed in each domain its placement
/// selects (ADR-0182 Decision 1). Reads the same inputs a member's own
/// scheduling pass reads.
///
/// # Errors
/// A message naming what could not be read (the `VMClass`, a listing); the
/// caller reports it as `Spread=Unknown` and carries on (ADR-0182
/// Decision 5).
async fn evaluate_domains(
    ctx: &Context,
    pool: &VirtualMachinePool,
    namespace: &str,
    revision: &str,
    image: &VMImage,
) -> std::result::Result<Vec<PoolFailureDomain>, String> {
    let class_api: Api<VMClass> = Api::all(ctx.client.clone());
    let class_name = &pool.spec.template.spec.class_ref.name;
    let class = class_api
        .get_opt(class_name)
        .await
        .map_err(|e| format!("reading VMClass {class_name:?}: {e}"))?
        .ok_or_else(|| format!("VMClass {class_name:?} not found"))?;
    let classes = class_api
        .list(&ListParams::default())
        .await
        .map_err(|e| format!("listing VMClasses: {e}"))?
        .items;
    let candidates = candidate_providers(ctx, namespace)
        .await
        .map_err(|e| format!("listing Providers: {e}"))?;
    let peers = placement_peers(ctx, namespace, candidates.source)
        .await
        .map_err(|e| format!("listing VirtualMachines: {e}"))?;
    let probe = build_member(pool, revision, &NewMember { address: None })
        .map_err(|e| format!("building the probe member: {e}"))?;
    Ok(domain_verdicts(
        &probe,
        &class,
        image,
        &candidates.providers,
        &peers,
        &classes,
    ))
}

pub fn error_policy(_pool: Arc<VirtualMachinePool>, err: &Error, _ctx: Arc<Context>) -> Action {
    warn!(error = %err, "VirtualMachinePool reconcile failed");
    requeue_on_error()
}

/// Stable identifier of the image build a member is created from. A rebuilt
/// image gets a new `OSArtifact`, hence a new UID; images with no managed
/// build fall back to the `VMImage`'s own generation. Either form fits a
/// label value.
#[must_use]
pub fn image_revision(image: &VMImage) -> String {
    image
        .status
        .as_ref()
        .and_then(|s| s.build_artifact.as_ref())
        .and_then(|b| b.os_artifact_uid.clone())
        .unwrap_or_else(|| format!("gen-{}", image.metadata.generation.unwrap_or(0)))
}

/// Project a member `VirtualMachine` onto what the planner needs.
#[must_use]
pub fn member_view(vm: &VirtualMachine, readiness: PoolReadiness, now: Timestamp) -> MemberView {
    let wanted = match readiness {
        PoolReadiness::GuestReady => condition_types::GUEST_READY,
        PoolReadiness::InfrastructureReady => condition_types::INFRASTRUCTURE_READY,
    };
    let ready_since = vm.status.as_ref().and_then(|s| {
        s.conditions
            .iter()
            .find(|c| c.type_ == wanted && c.status == condition_status::TRUE)
            .map(|c| c.last_transition_time.0)
    });

    let phase = if vm.metadata.deletion_timestamp.is_some() {
        MemberPhase::Deleting
    } else if vm.labels().contains_key(LABEL_CLAIM) {
        MemberPhase::Claimed
    } else if machine_expired(vm) {
        MemberPhase::Expired
    } else if enclave_stopped(vm) {
        MemberPhase::EnclaveStopped
    } else if ready_since.is_some() {
        MemberPhase::Ready
    } else {
        MemberPhase::Provisioning
    };

    let secs_since =
        |t: Timestamp| -> u64 { u64::try_from(now.as_second() - t.as_second()).unwrap_or(0) };
    let secs_until =
        |t: Timestamp| -> u64 { u64::try_from(t.as_second() - now.as_second()).unwrap_or(0) };

    MemberView {
        name: vm.name_any(),
        phase,
        age_secs: vm
            .metadata
            .creation_timestamp
            .as_ref()
            .map_or(0, |t| secs_since(t.0)),
        ready_for_secs: ready_since.map_or(0, secs_since),
        image_revision: vm
            .labels()
            .get(LABEL_POOL_IMAGE_REVISION)
            .cloned()
            .unwrap_or_default(),
        address: vm
            .spec
            .network_overrides
            .first()
            .and_then(|o| o.static_.address.parse::<Ipv4Addr>().ok()),
        expires_in_secs: vm
            .status
            .as_ref()
            .and_then(|s| s.expires_at.as_ref())
            .map(|t| secs_until(t.0)),
        placed: vm.status.as_ref().is_some_and(|s| s.scheduled.is_some()),
    }
}

/// One entry of `PoolAddressing.pool`, expanded into an inclusive
/// `AddressRange` (ADR-0056). Accepts the same three shapes MetalLB's
/// `IPAddressPool.spec.addresses` does:
///
/// - a single address: `"192.0.2.40"`
/// - an inclusive range, low-high: `"192.0.2.10-192.0.2.29"`
/// - a CIDR block: `"192.0.2.50/31"`, every address in the block included
fn parse_address_pool_entry(entry: &str) -> std::result::Result<AddressRange, String> {
    if let Some((network, prefix_len)) = entry.split_once('/') {
        let addr: Ipv4Addr = network
            .parse()
            .map_err(|e| format!("{entry:?}: invalid network {network:?}: {e}"))?;
        let prefix_len: u32 = prefix_len
            .parse()
            .map_err(|e| format!("{entry:?}: invalid prefix length {prefix_len:?}: {e}"))?;
        const MAX_IPV4_PREFIX_LEN: u32 = 32;
        if prefix_len > MAX_IPV4_PREFIX_LEN {
            return Err(format!(
                "{entry:?}: prefix length {prefix_len} exceeds {MAX_IPV4_PREFIX_LEN}"
            ));
        }
        let host_bits = MAX_IPV4_PREFIX_LEN - prefix_len;
        let mask = if host_bits == MAX_IPV4_PREFIX_LEN {
            0
        } else {
            u32::MAX << host_bits
        };
        let base = u32::from(addr) & mask;
        return Ok(AddressRange {
            start: Ipv4Addr::from(base),
            end: Ipv4Addr::from(base | !mask),
        });
    }
    if let Some((start, end)) = entry.split_once('-') {
        return Ok(AddressRange {
            start: start
                .parse()
                .map_err(|e| format!("{entry:?}: invalid range start {start:?}: {e}"))?,
            end: end
                .parse()
                .map_err(|e| format!("{entry:?}: invalid range end {end:?}: {e}"))?,
        });
    }
    let addr: Ipv4Addr = entry
        .parse()
        .map_err(|e| format!("{entry:?}: not a single address, range, or CIDR: {e}"))?;
    Ok(AddressRange {
        start: addr,
        end: addr,
    })
}

fn pool_inputs(
    pool: &VirtualMachinePool,
    revision: &str,
) -> std::result::Result<PoolInputs, String> {
    let address_ranges = match &pool.spec.addressing {
        None => Vec::new(),
        Some(a) => a
            .pool
            .iter()
            .map(|entry| {
                parse_address_pool_entry(entry).map_err(|e| format!("addressing.pool: {e}"))
            })
            .collect::<std::result::Result<Vec<_>, _>>()?,
    };
    Ok(PoolInputs {
        warm_replicas: pool.spec.warm_replicas,
        max_replicas: pool.spec.max_replicas,
        max_surge: pool.spec.max_surge,
        provisioning_timeout_secs: pool.spec.provisioning_timeout_seconds,
        max_idle_secs: pool.spec.max_idle_seconds,
        recycle_on_image_change: pool.spec.recycle_on_image_change,
        current_image_revision: revision.to_string(),
        address_ranges,
        min_remaining_lifetime_secs: pool.spec.min_remaining_lifetime_seconds_or_default(),
    })
}

/// Build one member from the pool's template. `generateName` rather than an
/// index: members are cattle, and an index invites someone to depend on it.
pub fn build_member(
    pool: &VirtualMachinePool,
    revision: &str,
    new: &NewMember,
) -> Result<VirtualMachine> {
    let pool_name = pool.name_any();
    let mut labels = pool.spec.template.labels.clone();
    labels.insert(LABEL_POOL.to_string(), pool_name.clone());
    labels.insert(LABEL_POOL_IMAGE_REVISION.to_string(), revision.to_string());

    let mut spec = pool.spec.template.spec.clone();
    if let (Some(addressing), Some(address)) = (&pool.spec.addressing, new.address) {
        spec.network_overrides
            .retain(|o| o.name != addressing.interface);
        spec.network_overrides
            .insert(0, stamp_address(addressing, address));
    }

    let owner: OwnerReference = pool
        .controller_owner_ref(&())
        .ok_or(Error::Missing("metadata.uid"))?;

    Ok(VirtualMachine {
        metadata: ObjectMeta {
            generate_name: Some(format!("{pool_name}-")),
            namespace: pool.namespace(),
            labels: Some(labels),
            annotations: Some(pool.spec.template.annotations.clone()),
            owner_references: Some(vec![owner]),
            ..ObjectMeta::default()
        },
        spec,
        status: None,
    })
}

fn stamp_address(a: &PoolAddressing, address: Ipv4Addr) -> NetworkInterfaceOverride {
    NetworkInterfaceOverride {
        name: a.interface.clone(),
        static_: StaticIpamConfig {
            address: address.to_string(),
            prefix: a.prefix,
            gateway: a.gateway.clone(),
            nameservers: a.nameservers.clone(),
            domain: a.domain.clone(),
        },
    }
}

fn existing_conditions(pool: &VirtualMachinePool) -> Vec<Condition> {
    pool.status
        .as_ref()
        .map(|s| s.conditions.clone())
        .unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
async fn publish(
    ctx: &Context,
    namespace: &str,
    name: &str,
    generation: i64,
    pool: &VirtualMachinePool,
    mut conditions: Vec<Condition>,
    views: &[MemberView],
    revision: &str,
    blocked: Option<(&'static str, String)>,
    domains: std::result::Result<Vec<PoolFailureDomain>, String>,
) -> Result<()> {
    let count = |p: MemberPhase| -> u32 {
        u32::try_from(views.iter().filter(|m| m.phase == p).count()).unwrap_or(u32::MAX)
    };
    let available = count(MemberPhase::Ready);
    let provisioning = count(MemberPhase::Provisioning);
    let claimed = count(MemberPhase::Claimed);

    // `set_condition` only moves lastTransitionTime on a real status flip,
    // same as every other banlieue status writer.
    let warm = available >= pool.spec.warm_replicas;
    set_condition(
        &mut conditions,
        pool_condition_types::WARM,
        if warm {
            condition_status::TRUE
        } else {
            condition_status::FALSE
        },
        warm_reason(warm, blocked.as_ref().map(|(r, _)| *r)),
        format!(
            "{available}/{} warm member(s) available",
            pool.spec.warm_replicas
        ),
        generation,
    );
    match blocked {
        Some((reason, message)) => set_condition(
            &mut conditions,
            pool_condition_types::CAPACITY,
            condition_status::FALSE,
            reason,
            message,
            generation,
        ),
        None => set_condition(
            &mut conditions,
            pool_condition_types::CAPACITY,
            condition_status::TRUE,
            pool_condition_reasons::WARM,
            "no creation blocked",
            generation,
        ),
    }

    let (spread_status, spread_reason, spread_message) =
        spread_condition(domains.as_ref().map(Vec::as_slice).map_err(String::as_str));
    set_condition(
        &mut conditions,
        pool_condition_types::SPREAD,
        spread_status,
        spread_reason,
        spread_message,
        generation,
    );
    let failure_domains = capped_failure_domains(domains.unwrap_or_default());

    let status = VirtualMachinePoolStatus {
        replicas: available + provisioning + claimed,
        available,
        provisioning,
        claimed,
        image_revision: Some(revision.to_string()),
        failure_domains,
        conditions,
        observed_generation: Some(generation),
    };

    let api: Api<VirtualMachinePool> = Api::namespaced(ctx.client.clone(), namespace);
    apply_status(&api, name, FIELD_MANAGER, &status, true).await?;
    Ok(())
}

#[cfg(test)]
#[path = "pool_tests.rs"]
mod pool_tests;
