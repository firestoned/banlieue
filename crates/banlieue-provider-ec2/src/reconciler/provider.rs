// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `Provider` reconciler for backend class `ec2`.
//!
//! Reads the region's availability zones and where each mapped instance type
//! is offered, on a slow cadence ([`PROVIDER_REQUEUE`]), and publishes one
//! failure domain per zone that offers at least one mapped instance type
//! (ADR-0158 Decision 3, ADR-0160). Never a fixed list of three.
//!
//! Each failure domain carries:
//!
//! - `name` `<provider>-<zone name>` (hashed to 63 characters when longer),
//!   and the labels `name` and `zone` beside the `Provider`'s own labels;
//! - `attributes.raw`: `zone` (this account's zone **name**, which the
//!   controller copies into `EC2Machine.spec.zone`), `zoneId` (the global
//!   zone ID, so two accounts compare, ADR-0158 Decision 3), `region`,
//!   `endpoint`, `vmClasses` (the comma-separated `VMClass`es whose mapped
//!   type is offered in that zone) and `tpmVmClasses` (those whose type
//!   supports NitroTPM 2.0 and UEFI boot, ADR-0167 Decision 5), and
//!   `amd64VmClasses` and `arm64VmClasses` (those whose type runs `x86_64` or
//!   `arm64`, so the scheduler can match a `VMImage`'s architecture; both
//!   published, possibly empty, when every offered type was described, and
//!   neither otherwise);
//! - the storage classes whose target in that zone names a `volumeType`, and
//!   the network classes whose target names a `subnetId` and
//!   `securityGroupIds`.
//!
//! - `capacity.cpus`: On-Demand vCPU quota **headroom** (ADR-0161 Decision
//!   1, ADR-0128's `FailureDomainCapacity`): for each mapped type offered in
//!   the zone, its family bucket's quota from Service Quotas
//!   (`GetServiceQuota`, `L-1216C47A` for the standard families, ADR-0174
//!   finding 8) less the vCPUs of every On-Demand instance in the region
//!   counted in that bucket (`pending`, `running` or `stopping`, banlieue's
//!   or not, sized by `DescribeInstanceTypes`); the smallest across the
//!   zone's types. Quotas are regional, so every zone repeats the figure and
//!   the scheduler counts it once per `Provider`. A type whose bucket has no
//!   mapped quota code contributes nothing; a zone with none publishes no
//!   `capacity` (unbounded to the scheduler), and a create the quota refuses
//!   is still reported on the machine (`QuotaExceeded`). Memory and disk are
//!   not quota-limited. A quota read that fails (other than throttling)
//!   publishes no capacity and says why in `ProviderReachable`'s message.
//!
//! The `Throttled` condition reports sustained throttling: `True`
//! (`SustainedThrottling`) while the client has seen at least
//! `banlieue_aws::retry::SUSTAINED_THROTTLE_COUNT` throttled answers within
//! `banlieue_aws::retry::SUSTAINED_THROTTLE_WINDOW`, across every call this
//! `Provider`'s client makes (machine reconciles included), and `False`
//! (`NotThrottled`) once it has recovered. While it is `True` the `Provider`
//! is read again after [`THROTTLED_REQUEUE`], so recovery is seen soon.
//!
//! A zone EC2 reports `unavailable` or `impaired` publishes no failure
//! domain. A mapped type offered in no zone, or a declared class usable in
//! no zone, sets `Ready=False` (`CapabilitiesIncomplete`). Throttling keeps
//! the last published failure domains and says so in a condition. An
//! unreachable or refusing EC2 (or STS) publishes none (the SDK's
//! `unreachable_provider_status`).
//!
//! The pass also triggers the orphan sweep (ADR-0158 Decision 5) on its own
//! slower clock ([`super::instances::SWEEP_INTERVAL`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use banlieue_api::banlieue::{
    FailureDomain, FailureDomainAttributes, FailureDomainCapacity, InstanceSizeMapping, Provider,
    ProviderStatus,
};
use banlieue_api::infrastructure::EC2Machine;
use banlieue_aws::Ec2Api;
use banlieue_aws::instance::MAX_DESCRIBE_INSTANCE_TYPES;
use banlieue_aws::quotas::vcpu_quota_code;
use banlieue_aws::retry::{SUSTAINED_THROTTLE_COUNT, SUSTAINED_THROTTLE_WINDOW};
use banlieue_aws::types::{AvailabilityZone, Instance, InstanceTypeInfo, InstanceTypeOffering};
use banlieue_provider_sdk::naming::truncate_with_hash;
use banlieue_provider_sdk::reconciler::{requeue_long, requeue_on_error};
use banlieue_provider_sdk::scope::ProviderScope;
use banlieue_provider_sdk::ssa::{FIELD_MANAGER_PROVIDER_EC2, apply_status};
use banlieue_provider_sdk::status::{
    condition_status, provider_condition_types as condition_types, set_condition,
    unreachable_provider_status,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kube::api::ListParams;
use kube::{ResourceExt, api::Api, runtime::controller::Action};
use tracing::{info, warn};

use crate::client::ec2_connection;
use crate::context::Context;
use crate::error::{Error, Result};
use crate::reconciler::instances::{SWEEP_INTERVAL, sweep};

/// The `ProviderClass` name this provider serves.
pub const PROVIDER_CLASS_NAME: &str = "ec2";
/// Storage target key: the EBS volume type (ADR-0160 Decision 4).
pub const TARGET_KEY_VOLUME_TYPE: &str = "volumeType";
/// Network target key: the subnet ID (zonal).
pub const TARGET_KEY_SUBNET_ID: &str = "subnetId";
/// Network target key: the comma-separated security group IDs.
pub const TARGET_KEY_SECURITY_GROUP_IDS: &str = "securityGroupIds";
/// Failure-domain label and raw key naming the zone (this account's name).
pub const KEY_ZONE: &str = "zone";
/// Failure-domain label mirroring the failure domain's own name.
pub const LABEL_NAME: &str = "name";
/// Raw key: the zone ID, the same in every account.
pub const RAW_KEY_ZONE_ID: &str = "zoneId";
/// Raw key: the region.
pub const RAW_KEY_REGION: &str = "region";
/// Raw key: the EC2 endpoint.
pub const RAW_KEY_ENDPOINT: &str = "endpoint";
/// Raw key: comma-separated `VMClass`es offered in this zone.
pub const RAW_KEY_VM_CLASSES: &str = "vmClasses";
/// Raw key: comma-separated `VMClass`es offered in this zone whose type
/// supports NitroTPM 2.0 and UEFI boot (ADR-0167 Decision 5).
pub const RAW_KEY_TPM_VM_CLASSES: &str = "tpmVmClasses";
/// Raw key: comma-separated `VMClass`es offered in this zone whose type
/// runs `x86_64` (a `VMImage` of architecture `amd64`).
pub const RAW_KEY_AMD64_VM_CLASSES: &str = "amd64VmClasses";
/// Raw key: comma-separated `VMClass`es offered in this zone whose type
/// runs `arm64` (a `VMImage` of architecture `arm64`).
pub const RAW_KEY_ARM64_VM_CLASSES: &str = "arm64VmClasses";
/// EC2's name for the architecture banlieue calls `amd64`.
const EC2_ARCH_X86_64: &str = "x86_64";
/// EC2's name for the architecture banlieue calls `arm64`.
const EC2_ARCH_ARM64: &str = "arm64";
/// How often zones and offerings are read again (ADR-0160).
pub const PROVIDER_REQUEUE: Duration = Duration::from_secs(600);
/// How long a throttled read waits: the client already retried it with
/// jittered back-off.
pub const THROTTLED_REQUEUE: Duration = Duration::from_secs(60);
/// Zone states that publish no failure domain.
const UNUSABLE_ZONE_STATES: [&str; 2] = ["unavailable", "impaired"];
/// The NitroTPM version a `tpmEnabled` class needs.
const NITRO_TPM_VERSION: &str = "2.0";
const LIST_SEPARATOR: &str = ",";

/// Condition type: AWS has throttled this `Provider`'s client persistently
/// (ADR-0174 Decision 2).
pub const THROTTLED_CONDITION: &str = "Throttled";

/// Stable `reason` strings.
pub mod reasons {
    /// `Throttled=True`: sustained throttling.
    pub const SUSTAINED_THROTTLING: &str = "SustainedThrottling";
    /// `Throttled=False`: not throttled persistently.
    pub const NOT_THROTTLED: &str = "NotThrottled";
    /// Everything declared is usable somewhere.
    pub const RECONCILED: &str = "Reconciled";
    /// A mapped type or declared class is usable in no zone.
    pub const CAPABILITIES_INCOMPLETE: &str = "CapabilitiesIncomplete";
    /// EC2 throttled the read; the last failure domains are kept.
    pub const THROTTLED: &str = "Throttled";
    /// EC2 or STS could not be reached, or answered with an error.
    pub const CONNECT_FAILED: &str = "ConnectFailed";
    /// STS or EC2 refused the identity or the action.
    pub const UNAUTHORIZED: &str = "Unauthorized";
    /// `spec.connection.ec2` is missing or unusable.
    pub const CONNECTION_INVALID: &str = "ConnectionInvalid";
}

/// The stable reason for a failure, so operators can match on it.
#[must_use]
pub fn failure_reason(e: &Error) -> &'static str {
    match e {
        Error::Invalid { .. } | Error::Missing(_) => reasons::CONNECTION_INVALID,
        Error::Aws(banlieue_aws::Error::Forbidden(_) | banlieue_aws::Error::Unauthenticated(_)) => {
            reasons::UNAUTHORIZED
        }
        Error::Aws(banlieue_aws::Error::Invalid(_)) => reasons::CONNECTION_INVALID,
        _ => reasons::CONNECT_FAILED,
    }
}

/// The failure domain name for `zone` of `provider`: `<provider>-<zone>`,
/// hashed down to 63 characters (a label value) when longer.
#[must_use]
pub fn failure_domain_name(provider: &str, zone: &str) -> String {
    truncate_with_hash(&format!("{provider}-{zone}"))
}

/// Every instance type the `Provider` maps, per-zone overrides included,
/// sorted and without repeats.
#[must_use]
pub fn mapped_types(sizes: &[InstanceSizeMapping]) -> Vec<String> {
    sizes
        .iter()
        .flat_map(|m| {
            std::iter::once(m.size.clone()).chain(m.per_zone.iter().map(|z| z.size.clone()))
        })
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect()
}

/// Whether `info` can run a `tpmEnabled` machine: NitroTPM 2.0 and UEFI.
fn supports_nitro_tpm(info: &InstanceTypeInfo) -> bool {
    info.nitro_tpm_supported
        && info.supports_uefi()
        && info
            .nitro_tpm_versions
            .iter()
            .any(|v| v == NITRO_TPM_VERSION)
}

/// The `(amd64, arm64)` comma-separated class lists for the `usable`
/// `(class, instance type)` pairs of one zone, or `None` when a type was not
/// described (its architecture is unknown, so neither list is published and
/// the scheduler does not judge architecture there).
#[must_use]
pub fn architecture_lists(
    region: &RegionView,
    usable: &[(&str, &str)],
) -> Option<(String, String)> {
    let mut amd64: Vec<&str> = Vec::new();
    let mut arm64: Vec<&str> = Vec::new();
    for (class, instance_type) in usable {
        let info = region.info(instance_type)?;
        if info.architectures.iter().any(|a| a == EC2_ARCH_X86_64) {
            amd64.push(class);
        }
        if info.architectures.iter().any(|a| a == EC2_ARCH_ARM64) {
            arm64.push(class);
        }
    }
    Some((amd64.join(LIST_SEPARATOR), arm64.join(LIST_SEPARATOR)))
}

fn target_has(target: Option<&BTreeMap<String, String>>, key: &str) -> bool {
    target
        .and_then(|t| t.get(key))
        .is_some_and(|v| !v.trim().is_empty())
}

/// What EC2 said about the region, read by [`probe`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegionView {
    /// `DescribeAvailabilityZones`.
    pub zones: Vec<AvailabilityZone>,
    /// `DescribeInstanceTypeOfferings` by zone ID for the mapped types.
    pub offerings: Vec<InstanceTypeOffering>,
    /// `DescribeInstanceTypes` for the mapped types offered somewhere.
    pub types: Vec<InstanceTypeInfo>,
    /// On-Demand vCPU headroom per quota code, for the buckets of the
    /// mapped types offered somewhere whose quota Service Quotas knows
    /// ([`quota_headroom`]).
    pub quota_headroom: BTreeMap<String, u32>,
    /// Why the quota could not be read, when it could not: no `capacity` is
    /// published then.
    pub quota_error: Option<String>,
}

impl RegionView {
    fn offered(&self, instance_type: &str, zone_id: &str) -> bool {
        self.offerings
            .iter()
            .any(|o| o.instance_type == instance_type && o.location == zone_id)
    }

    fn info(&self, instance_type: &str) -> Option<&InstanceTypeInfo> {
        self.types.iter().find(|t| t.instance_type == instance_type)
    }

    /// The headroom of the zone whose usable types are `types`: the
    /// smallest headroom among their buckets, or `None` when no bucket has
    /// a known quota.
    fn zone_headroom(&self, types: &[&str]) -> Option<u32> {
        banlieue_cloud::capacity::zone_capacity(
            types
                .iter()
                .filter_map(|t| vcpu_quota_code(t))
                .filter_map(|code| self.quota_headroom.get(code).copied())
                .map(u64::from),
        )
    }
}

/// On-Demand vCPU headroom per quota code (ADR-0161 Decision 1): each
/// code's `limits` value less the vCPUs (`vcpus`, by instance type) of the
/// On-Demand instances in `active` counted in that bucket. Saturates at 0.
/// An active instance of a type missing from `vcpus` counts its bucket's
/// whole limit, so an unknown size never inflates the headroom. Pure.
#[must_use]
pub fn quota_headroom(
    limits: &BTreeMap<String, u32>,
    active: &[Instance],
    vcpus: &BTreeMap<String, u32>,
) -> BTreeMap<String, u32> {
    let mut used: BTreeMap<&str, u64> = BTreeMap::new();
    for instance in active.iter().filter(|i| i.is_on_demand()) {
        let Some(code) = vcpu_quota_code(&instance.instance_type) else {
            continue;
        };
        let Some(limit) = limits.get(code) else {
            continue;
        };
        let cost = vcpus
            .get(&instance.instance_type)
            .copied()
            .unwrap_or(*limit);
        *used.entry(code).or_default() += u64::from(cost);
    }
    limits
        .iter()
        .map(|(code, limit)| {
            let spent = used.get(code.as_str()).copied().unwrap_or(0);
            let left = banlieue_cloud::capacity::headroom(u64::from(*limit), spent);
            (code.clone(), u32::try_from(left).unwrap_or(u32::MAX))
        })
        .collect()
}

/// Sets the `Throttled` condition: `True` while `sustained`, `False` once
/// recovered.
pub fn set_throttling_condition(conditions: &mut Vec<Condition>, sustained: bool, generation: i64) {
    if sustained {
        set_condition(
            conditions,
            THROTTLED_CONDITION,
            condition_status::TRUE,
            reasons::SUSTAINED_THROTTLING,
            format!(
                "AWS throttled at least {SUSTAINED_THROTTLE_COUNT} calls within {}s; calls are retried with back-off and reconciles slow down",
                SUSTAINED_THROTTLE_WINDOW.as_secs()
            ),
            generation,
        );
        return;
    }
    set_condition(
        conditions,
        THROTTLED_CONDITION,
        condition_status::FALSE,
        reasons::NOT_THROTTLED,
        format!(
            "fewer than {SUSTAINED_THROTTLE_COUNT} throttled calls within {}s",
            SUSTAINED_THROTTLE_WINDOW.as_secs()
        ),
        generation,
    );
}

/// The `Provider` status for what EC2 returned. Pure.
#[must_use]
pub fn compute_status(provider: &Provider, region: &RegionView, generation: i64) -> ProviderStatus {
    let caps = &provider.spec.capabilities;
    let provider_name = provider.name_any();
    let ec2 = provider.spec.connection.ec2.clone().unwrap_or_default();
    let mut zones: Vec<&AvailabilityZone> = region
        .zones
        .iter()
        .filter(|z| !UNUSABLE_ZONE_STATES.contains(&z.state.as_str()))
        .collect();
    zones.sort_by(|a, b| a.name.cmp(&b.name));
    let mut domains = Vec::new();
    let mut classes_seen: BTreeSet<String> = BTreeSet::new();
    let mut storage_seen: BTreeSet<String> = BTreeSet::new();
    let mut network_seen: BTreeSet<String> = BTreeSet::new();

    for zone in zones {
        let usable: Vec<(&str, &str)> = caps
            .instance_sizes
            .iter()
            .map(|m| (m.vm_class.as_str(), m.size_for_zone(&zone.name)))
            .filter(|(_, t)| region.offered(t, &zone.id))
            .collect();
        if usable.is_empty() {
            continue;
        }
        let vm_classes: Vec<&str> = usable.iter().map(|(class, _)| *class).collect();
        let usable_types: Vec<&str> = usable.iter().map(|(_, t)| *t).collect();
        let capacity = region
            .zone_headroom(&usable_types)
            .map(|cpus| FailureDomainCapacity {
                cpus: Some(cpus),
                ..FailureDomainCapacity::default()
            });
        let tpm_classes: Vec<&str> = usable
            .iter()
            .filter(|(_, t)| region.info(t).is_some_and(supports_nitro_tpm))
            .map(|(class, _)| *class)
            .collect();
        classes_seen.extend(vm_classes.iter().map(|c| (*c).to_string()));

        let storage: Vec<String> = caps
            .storage_classes
            .iter()
            .filter(|c| target_has(c.target_for_zone(&zone.name), TARGET_KEY_VOLUME_TYPE))
            .map(|c| c.name.clone())
            .collect();
        let network: Vec<String> = caps
            .network_classes
            .iter()
            .filter(|c| {
                let t = c.target_for_zone(&zone.name);
                target_has(t, TARGET_KEY_SUBNET_ID) && target_has(t, TARGET_KEY_SECURITY_GROUP_IDS)
            })
            .map(|c| c.name.clone())
            .collect();
        storage_seen.extend(storage.iter().cloned());
        network_seen.extend(network.iter().cloned());

        let name = failure_domain_name(&provider_name, &zone.name);
        let mut labels = provider.metadata.labels.clone().unwrap_or_default();
        labels.insert(LABEL_NAME.to_string(), name.clone());
        labels.insert(KEY_ZONE.to_string(), zone.name.clone());
        let mut raw = BTreeMap::from([
            (KEY_ZONE.to_string(), zone.name.clone()),
            (RAW_KEY_ZONE_ID.to_string(), zone.id.clone()),
            (RAW_KEY_REGION.to_string(), ec2.region.clone()),
            (
                RAW_KEY_ENDPOINT.to_string(),
                provider.spec.connection.endpoint.clone(),
            ),
            (
                RAW_KEY_VM_CLASSES.to_string(),
                vm_classes.join(LIST_SEPARATOR),
            ),
            (
                RAW_KEY_TPM_VM_CLASSES.to_string(),
                tpm_classes.join(LIST_SEPARATOR),
            ),
        ]);
        if let Some((amd64, arm64)) = architecture_lists(region, &usable) {
            raw.insert(RAW_KEY_AMD64_VM_CLASSES.to_string(), amd64);
            raw.insert(RAW_KEY_ARM64_VM_CLASSES.to_string(), arm64);
        }
        domains.push(FailureDomain {
            name,
            labels,
            attributes: FailureDomainAttributes {
                available_storage_classes: storage,
                available_network_classes: network,
                features: caps.features.clone(),
                raw,
                capacity,
            },
        });
    }

    let mut problems: Vec<String> = Vec::new();
    if caps.instance_sizes.is_empty() {
        problems.push("no instanceSizes declared; no VMClass can run here".to_string());
    }
    for mapping in &caps.instance_sizes {
        if !classes_seen.contains(&mapping.vm_class) {
            problems.push(format!(
                "instanceSize {} for VMClass {} is not offered in any usable zone of {}",
                mapping.size, mapping.vm_class, ec2.region
            ));
        }
    }
    for class in &caps.storage_classes {
        if !storage_seen.contains(&class.name) {
            problems.push(format!(
                "storageClass {}: no `{TARGET_KEY_VOLUME_TYPE}` target in any usable zone",
                class.name
            ));
        }
    }
    for class in &caps.network_classes {
        if !network_seen.contains(&class.name) {
            problems.push(format!(
                "networkClass {}: no `{TARGET_KEY_SUBNET_ID}` and `{TARGET_KEY_SECURITY_GROUP_IDS}` target in any usable zone",
                class.name
            ));
        }
    }

    let mut conditions = Vec::new();
    set_condition(
        &mut conditions,
        condition_types::PROVIDER_REACHABLE,
        condition_status::TRUE,
        reasons::RECONCILED,
        format!(
            "read {} zone(s) and {} offering(s) in {}; {} usable zone(s){}",
            region.zones.len(),
            region.offerings.len(),
            ec2.region,
            domains.len(),
            region
                .quota_error
                .as_deref()
                .map(|e| format!("; vCPU quota not read, no capacity published: {e}"))
                .unwrap_or_default()
        ),
        generation,
    );
    if problems.is_empty() {
        set_condition(
            &mut conditions,
            condition_types::READY,
            condition_status::TRUE,
            reasons::RECONCILED,
            "all declared capabilities are usable".to_string(),
            generation,
        );
    } else {
        set_condition(
            &mut conditions,
            condition_types::READY,
            condition_status::FALSE,
            reasons::CAPABILITIES_INCOMPLETE,
            format!("declared but not usable: {}", problems.join("; ")),
            generation,
        );
    }

    ProviderStatus {
        failure_domains: domains,
        conditions,
        workload: None,
        observed_generation: Some(generation),
        ek_ca_certificates: vec![],
        // Never applied here: the machine reconciler writes it (ADR-0178
        // Decision 2, wired for EC2 by ADR-0158 Decision 7).
        zone_skips: Vec::new(),
    }
}

/// The status while EC2 throttles the provider: the last failure domains,
/// unchanged, with `Ready=False` (`Throttled`) saying why they are not fresh.
#[must_use]
pub fn throttled_status(prior: Option<&ProviderStatus>, generation: i64) -> ProviderStatus {
    let mut status = prior.cloned().unwrap_or_default();
    status.workload = None;
    // The machine reconciler's field (ADR-0178 Decision 2): applying it here
    // would make this field manager a co-owner of every entry.
    status.zone_skips.clear();
    set_condition(
        &mut status.conditions,
        condition_types::READY,
        condition_status::FALSE,
        reasons::THROTTLED,
        format!(
            "EC2 throttled the zone and offering read; retrying in {}s with the last failure domains",
            THROTTLED_REQUEUE.as_secs()
        ),
        generation,
    );
    status.observed_generation = Some(generation);
    status
}

/// Reads zones, offerings and type details for the `Provider`'s mapped
/// types. Types offered nowhere are not described: EC2 refuses a type it
/// does not know, and one mistyped mapping must not hide every zone.
///
/// # Errors
/// The first EC2 error.
pub async fn read_region(
    api: &dyn Ec2Api,
    provider: &Provider,
) -> banlieue_aws::Result<RegionView> {
    let zones = api.availability_zones().await?;
    let types = mapped_types(&provider.spec.capabilities.instance_sizes);
    if types.is_empty() {
        return Ok(RegionView {
            zones,
            ..RegionView::default()
        });
    }
    let offerings = api.instance_type_offerings(&types).await?;
    let offered: Vec<String> = offerings
        .iter()
        .map(|o| o.instance_type.clone())
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect();
    let mut infos = Vec::new();
    for chunk in offered.chunks(MAX_DESCRIBE_INSTANCE_TYPES) {
        infos.extend(api.instance_types(chunk).await?);
    }
    let (quota_headroom, quota_error) = match read_quotas(api, &offered, &infos).await {
        Ok(headroom) => (headroom, None),
        Err(e) if e.is_throttled() => return Err(e),
        Err(e) => {
            warn!(error = %e, "vCPU quota not read; no capacity published");
            (BTreeMap::new(), Some(e.status_message()))
        }
    };
    Ok(RegionView {
        zones,
        offerings,
        types: infos,
        quota_headroom,
        quota_error,
    })
}

/// The vCPU headroom per quota code for the buckets of `offered` (ADR-0161
/// Decision 1): `GetServiceQuota` for each bucket's code, then the region's
/// active instances, sized from `known` or, for types not among them,
/// `DescribeInstanceTypes`. Codes Service Quotas does not know are left out.
///
/// # Errors
/// The first AWS error.
pub async fn read_quotas(
    api: &dyn Ec2Api,
    offered: &[String],
    known: &[InstanceTypeInfo],
) -> banlieue_aws::Result<BTreeMap<String, u32>> {
    let codes: BTreeSet<&str> = offered.iter().filter_map(|t| vcpu_quota_code(t)).collect();
    let mut limits: BTreeMap<String, u32> = BTreeMap::new();
    for code in codes {
        if let Some(quota) = api.ec2_service_quota(code).await? {
            limits.insert(code.to_string(), quota.whole_units());
        }
    }
    if limits.is_empty() {
        return Ok(limits);
    }
    let active: Vec<Instance> = api
        .find_active_instances()
        .await?
        .into_iter()
        .filter(|i| {
            i.is_on_demand()
                && vcpu_quota_code(&i.instance_type).is_some_and(|c| limits.contains_key(c))
        })
        .collect();
    let mut vcpus: BTreeMap<String, u32> = known
        .iter()
        .map(|t| (t.instance_type.clone(), t.default_vcpus))
        .collect();
    let unknown: Vec<String> = active
        .iter()
        .map(|i| i.instance_type.clone())
        .filter(|t| !t.is_empty() && !vcpus.contains_key(t))
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect();
    for chunk in unknown.chunks(MAX_DESCRIBE_INSTANCE_TYPES) {
        for info in api.instance_types(chunk).await? {
            vcpus.insert(info.instance_type, info.default_vcpus);
        }
    }
    Ok(quota_headroom(&limits, &active, &vcpus))
}

/// Read the region for the `Provider` and compute its status.
///
/// # Errors
/// [`Error::Invalid`] without `connection.ec2`; [`Error::Aws`] when EC2
/// cannot be read.
pub async fn probe(
    api: &dyn Ec2Api,
    provider: &Provider,
    generation: i64,
) -> Result<ProviderStatus> {
    ec2_connection(&provider.spec.connection)?;
    let region = read_region(api, provider).await?;
    Ok(compute_status(provider, &region, generation))
}

/// Reconcile one `Provider` of class `ec2`.
///
/// # Errors
/// [`Error`] only if the status patch itself fails; EC2 and identity
/// failures are published as conditions instead.
pub async fn reconcile(provider: Arc<Provider>, ctx: Arc<Context>) -> Result<Action> {
    let name = provider.name_any();
    let namespace = provider.namespace().unwrap_or_default();
    let generation = provider.metadata.generation.unwrap_or(0);
    let span = tracing::info_span!("reconcile", kind = "Provider", %name, generation);
    let _enter = span.enter();

    if provider.spec.provider_class_ref.name != PROVIDER_CLASS_NAME || provider.spec.paused {
        return Ok(requeue_long());
    }
    info!(endpoint = %provider.spec.connection.endpoint, "reconciling ec2 Provider");

    let api = match ctx.ec2.build(&provider).await {
        Ok(api) => api,
        Err(e) => {
            let status =
                unreachable_provider_status(generation, failure_reason(&e), e.status_message());
            patch_status(&ctx, &name, &namespace, provider.status.as_ref(), status).await?;
            return Ok(requeue_on_error());
        }
    };

    let probed = probe(api.as_ref(), &provider, generation).await;
    // Read after the probe, whose own calls count too.
    let sustained = api.throttling_sustained();
    match probed {
        Ok(mut status) => {
            set_throttling_condition(&mut status.conditions, sustained, generation);
            patch_status(&ctx, &name, &namespace, provider.status.as_ref(), status).await?;
        }
        Err(Error::Aws(e)) if e.is_throttled() => {
            let mut status = throttled_status(provider.status.as_ref(), generation);
            set_throttling_condition(&mut status.conditions, sustained, generation);
            patch_status(&ctx, &name, &namespace, provider.status.as_ref(), status).await?;
            return Ok(Action::requeue(THROTTLED_REQUEUE));
        }
        Err(e) => {
            warn!(error = %e, "ec2 Provider probe failed");
            let mut status =
                unreachable_provider_status(generation, failure_reason(&e), e.status_message());
            set_throttling_condition(&mut status.conditions, sustained, generation);
            patch_status(&ctx, &name, &namespace, provider.status.as_ref(), status).await?;
            return Ok(requeue_on_error());
        }
    }

    let key = format!("{namespace}.{name}");
    if ctx.sweep_clock.due(&key, Instant::now(), SWEEP_INTERVAL) {
        run_sweep(&ctx, api.as_ref(), &namespace, &key).await;
    }
    Ok(Action::requeue(provider_requeue(sustained)))
}

/// When the `Provider` is read again: soon while throttling is sustained,
/// so the `Throttled` condition clears soon after recovery, else on the
/// slow cadence.
#[must_use]
pub fn provider_requeue(throttling_sustained: bool) -> Duration {
    if throttling_sustained {
        return THROTTLED_REQUEUE;
    }
    PROVIDER_REQUEUE
}

/// The namespace the sweep must stay inside: `None` when this provider lists
/// machines cluster-wide (a shared provider), else the one namespace its
/// listing covers. A machine outside that namespace is invisible to the
/// listing, so its instances must never be judged (ADR-0158 Decision 5).
pub(crate) fn sweep_namespace<'a>(
    scope: Option<&'a ProviderScope>,
    home: &'a str,
) -> Option<&'a str> {
    match scope {
        Some(scope) if scope.selector().is_some() => None,
        _ => Some(home),
    }
}

/// The UID of every `EC2Machine` this provider can see, deleting ones
/// included. Listed through the provider's scope, the same API its machine
/// watch uses.
async fn live_machine_uids(ctx: &Context, home: &str) -> Result<BTreeSet<String>> {
    let api: Api<EC2Machine> = match ctx.scope() {
        Some(scope) => scope.api(&ctx.client),
        None => Api::namespaced(ctx.client.clone(), home),
    };
    let listed = api.list(&ListParams::default()).await?;
    Ok(listed.items.iter().filter_map(ResourceExt::uid).collect())
}

/// One orphan sweep for the `Provider` `key` in `home`. Never fails the
/// reconcile: a sweep that cannot list or terminate waits for the next pass,
/// and a failed machine listing skips the pass entirely, since every UID
/// missing from it would read as an orphan.
async fn run_sweep(ctx: &Context, api: &dyn Ec2Api, home: &str, key: &str) {
    let live = match live_machine_uids(ctx, home).await {
        Ok(live) => live,
        Err(e) => {
            warn!(error = %e, "orphan sweep skipped: cannot list EC2Machines");
            ctx.sweep_metrics.record_skipped(key);
            return;
        }
    };
    match sweep(
        api,
        key,
        &live,
        sweep_namespace(ctx.scope(), home),
        jiff::Timestamp::now(),
    )
    .await
    {
        Ok(report) => {
            info!(
                found = report.found,
                deleted = report.deleted.len(),
                failed = report.failed.len(),
                deferred = report.deferred,
                throttled = report.throttled.is_some(),
                "orphan sweep finished"
            );
            ctx.sweep_metrics.record(key, &report);
        }
        Err(e) => {
            warn!(error = %e, "orphan sweep skipped: cannot list the Provider's instances");
            ctx.sweep_metrics.record_skipped(key);
        }
    }
}

/// Applies `status` to the `Provider`, keeping the transition time of each
/// condition whose status `prior` already had
/// ([`banlieue_provider_sdk::status::keep_transition_times`]), so the same
/// outcome twice is one write and wakes no watcher.
async fn patch_status(
    ctx: &Context,
    name: &str,
    namespace: &str,
    prior: Option<&ProviderStatus>,
    mut status: ProviderStatus,
) -> Result<()> {
    if let Some(prior) = prior {
        banlieue_provider_sdk::status::keep_transition_times(
            &mut status.conditions,
            &prior.conditions,
        );
    }
    let api: Api<Provider> = Api::namespaced(ctx.client.clone(), namespace);
    apply_status(&api, name, FIELD_MANAGER_PROVIDER_EC2, &status, true).await?;
    Ok(())
}

#[cfg(test)]
#[path = "provider_tests.rs"]
mod provider_tests;
