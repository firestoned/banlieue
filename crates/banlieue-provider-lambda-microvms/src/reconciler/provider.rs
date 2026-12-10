// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `Provider` reconciler for backend class `lambda-microvms` (ADR-0169
//! Decisions 1 and 6).
//!
//! A `lambda-microvms` `Provider` is one account, one region and one
//! architecture, and the region is its **one** failure domain: the service
//! has no zones. On a slow cadence ([`PROVIDER_REQUEUE`]) it:
//!
//! - checks the connection (the factory refuses a bad one before any
//!   credential is sent) and the capabilities: every `instanceSizes` size
//!   is a MicroVM size with no `perZone` override, every network class names
//!   a connector ARN, and every mapped `VMClass` exists and fits its size's
//!   peak (half a vCPU per GiB of baseline memory, bursting to four times
//!   both). A mapping that does not fit is refused here
//!   (`Ready=False`, `CapabilitiesIncomplete`) and its class is not offered;
//! - assumes its role by web identity (through the client factory) and
//!   reads the baseline-memory quota for its architecture from Service
//!   Quotas, less the baseline memory of every MicroVM not terminated in the
//!   account ([`crate::reconciler::microvms::used_baseline_mib`]): the
//!   headroom is `capacity.memoryAvailableMiB` (ADR-0161 Decision 1,
//!   `banlieue_cloud::capacity`). The quota code is not published by AWS,
//!   so it comes from configuration ([`crate::context::QuotaConfig`]); with
//!   none, or when the read fails, no capacity is published and
//!   `ProviderReachable`'s message says why;
//! - publishes the failure domain named the region itself (the controller
//!   writes the region as the machine's `failureDomain`), with `attributes.raw`
//!   `region`, `endpoint`, `architecture`, `vmClasses` (the classes that fit
//!   their size) and `amd64VmClasses` / `arm64VmClasses` (the same classes
//!   under the `Provider`'s architecture, the other empty), the network
//!   classes that name a connector, and no storage class (a MicroVM has no
//!   disk of its own). Its capacity carries `memoryAvailableMiB` only, never
//!   `cpus`;
//! - runs the orphan sweep on its own slower clock
//!   ([`crate::reconciler::microvms::SWEEP_INTERVAL`]).
//!
//! Throttling keeps the last failure domain and says so; sustained
//! throttling sets the `Throttled` condition, as on EC2.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use banlieue_api::banlieue::{
    Architecture, FailureDomain, FailureDomainAttributes, FailureDomainCapacity,
    LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY, Provider, ProviderStatus, VMClass,
};
use banlieue_api::infrastructure::lambda_microvm_machine::{size_fits, size_peak};
use banlieue_api::infrastructure::{
    LAMBDA_MICROVMS_PROVIDER_CLASS, LambdaMicrovmMachine, parse_lambda_microvm_provider_id,
};
use banlieue_aws::LambdaMicrovmsApi;
use banlieue_aws::lambda_microvms::Architecture as AwsArchitecture;
use banlieue_aws::retry::{SUSTAINED_THROTTLE_COUNT, SUSTAINED_THROTTLE_WINDOW};
use banlieue_provider_sdk::reconciler::{requeue_long, requeue_on_error};
use banlieue_provider_sdk::ssa::{FIELD_MANAGER_PROVIDER_LAMBDA_MICROVMS, apply_status};
use banlieue_provider_sdk::status::{
    condition_status, provider_condition_types as condition_types, set_condition,
    unreachable_provider_status,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kube::api::ListParams;
use kube::{ResourceExt, api::Api, runtime::controller::Action};
use tracing::{info, warn};

use crate::client::lambda_connection;
use crate::context::{Context, QuotaConfig};
use crate::error::{Error, Result};
use crate::reconciler::microvms::{SWEEP_INTERVAL, sweep, used_baseline_mib};

/// The `ProviderClass` name this provider serves.
pub const PROVIDER_CLASS_NAME: &str = LAMBDA_MICROVMS_PROVIDER_CLASS;
/// Failure-domain label mirroring the failure domain's own name.
pub const LABEL_NAME: &str = "name";
/// Failure-domain label and raw key naming the region.
pub const KEY_REGION: &str = "region";
/// Raw key: the Lambda endpoint.
pub const RAW_KEY_ENDPOINT: &str = "endpoint";
/// Raw key: the `Provider`'s architecture (`amd64` or `arm64`).
pub const RAW_KEY_ARCHITECTURE: &str = "architecture";
/// Raw key: comma-separated `VMClass`es that fit their mapped size.
pub const RAW_KEY_VM_CLASSES: &str = "vmClasses";
/// Raw key: those classes when the `Provider` runs `amd64`, else empty.
pub const RAW_KEY_AMD64_VM_CLASSES: &str = "amd64VmClasses";
/// Raw key: those classes when the `Provider` runs `arm64`, else empty.
pub const RAW_KEY_ARM64_VM_CLASSES: &str = "arm64VmClasses";
/// How often the quota and the classes are read again.
pub const PROVIDER_REQUEUE: Duration = Duration::from_secs(600);
/// How long a throttled read waits: the client already retried it with
/// jittered back-off.
pub const THROTTLED_REQUEUE: Duration = Duration::from_secs(60);
const LIST_SEPARATOR: &str = ",";
/// `banlieue`'s name for each architecture, as `VMImage` writes it.
const ARCH_AMD64: &str = "amd64";
const ARCH_ARM64: &str = "arm64";

/// Condition type: AWS has throttled this `Provider`'s client persistently.
pub const THROTTLED_CONDITION: &str = "Throttled";

/// Stable `reason` strings.
pub mod reasons {
    /// `Throttled=True`: sustained throttling.
    pub const SUSTAINED_THROTTLING: &str = "SustainedThrottling";
    /// `Throttled=False`: not throttled persistently.
    pub const NOT_THROTTLED: &str = "NotThrottled";
    /// Everything declared is usable.
    pub const RECONCILED: &str = "Reconciled";
    /// A mapping or class is not usable.
    pub const CAPABILITIES_INCOMPLETE: &str = "CapabilitiesIncomplete";
    /// The service throttled the read; the last failure domain is kept.
    pub const THROTTLED: &str = "Throttled";
    /// The service or STS could not be reached, or answered with an error.
    pub const CONNECT_FAILED: &str = "ConnectFailed";
    /// STS or the service refused the identity or the action.
    pub const UNAUTHORIZED: &str = "Unauthorized";
    /// `spec.connection.lambdaMicrovms` is missing or unusable.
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

/// The failure domain name for `region`: the region itself, the value the
/// controller writes into `LambdaMicrovmMachine.spec.failureDomain`
/// (ADR-0169 Decision 2). A region name is always a valid label value.
#[must_use]
pub fn failure_domain_name(region: &str) -> String {
    region.to_string()
}

/// The service's name for `architecture`.
#[must_use]
pub fn aws_architecture(architecture: &Architecture) -> AwsArchitecture {
    match architecture {
        Architecture::Arm64 => AwsArchitecture::Arm64,
        Architecture::Amd64 => AwsArchitecture::X86_64,
    }
}

/// banlieue's name for `architecture`.
#[must_use]
pub fn architecture_name(architecture: &Architecture) -> &'static str {
    match architecture {
        Architecture::Arm64 => ARCH_ARM64,
        Architecture::Amd64 => ARCH_AMD64,
    }
}

/// A mapped `VMClass`'s vCPUs and memory, MiB, as read; `None` when the
/// class does not exist.
pub type ClassShapes = BTreeMap<String, Option<(u32, u32)>>;

/// What was read for one pass, from AWS and the cluster.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegionView {
    /// The baseline-memory quota for the architecture, MiB, when read.
    pub quota_mib: Option<u64>,
    /// The baseline memory every MicroVM not terminated holds on the
    /// architecture, MiB.
    pub used_mib: u64,
    /// Why no capacity is published, when none is.
    pub quota_note: Option<String>,
    /// Every mapped `VMClass`'s shape.
    pub classes: ClassShapes,
}

impl RegionView {
    /// The headroom, MiB, when the quota is known.
    #[must_use]
    pub fn headroom_mib(&self) -> Option<u64> {
        self.quota_mib
            .map(|quota| banlieue_cloud::capacity::headroom(quota, self.used_mib))
    }
}

/// Which mapped classes fit their size, and what is wrong with the rest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClassCheck {
    /// The classes that may run here, in mapping order.
    pub usable: Vec<String>,
    /// Human-readable problems: a bad size, a missing class, a class over
    /// its size's peak.
    pub problems: Vec<String>,
}

/// Checks every `instanceSizes` mapping of `provider` against the class
/// shapes in `classes` (ADR-0169 Decision 1). Pure.
#[must_use]
pub fn check_classes(provider: &Provider, classes: &ClassShapes) -> ClassCheck {
    let caps = &provider.spec.capabilities;
    let mut check = ClassCheck::default();
    if caps.instance_sizes.is_empty() {
        check
            .problems
            .push("no instanceSizes declared; no VMClass can run here".to_string());
    }
    for mapping in &caps.instance_sizes {
        let Some(size) = caps.lambda_microvm_size_for(&mapping.vm_class) else {
            check.problems.push(format!(
                "instanceSizes: {:?} for {} is not a MicroVM size (MiB)",
                mapping.size, mapping.vm_class
            ));
            continue;
        };
        if !mapping.per_zone.is_empty() {
            check.problems.push(format!(
                "instanceSizes: {} sets perZone; a lambda-microvms Provider has no zones",
                mapping.vm_class
            ));
            continue;
        }
        let Some(Some((cpus, memory))) = classes.get(&mapping.vm_class) else {
            check.problems.push(format!(
                "instanceSizes: VMClass {} does not exist",
                mapping.vm_class
            ));
            continue;
        };
        if !size_fits(size, *cpus, *memory) {
            let (peak_cpus, peak_memory) = size_peak(size).unwrap_or_default();
            check.problems.push(format!(
                "instanceSizes: VMClass {} asks for {cpus} vCPUs and {memory} MiB; a {size} MiB \
                 MicroVM bursts to {peak_cpus} vCPUs and {peak_memory} MiB",
                mapping.vm_class
            ));
            continue;
        }
        check.usable.push(mapping.vm_class.clone());
    }
    check
}

/// The network classes of `provider` whose target names a connector ARN.
fn usable_networks(provider: &Provider) -> (Vec<String>, Vec<String>) {
    let mut usable = Vec::new();
    let mut problems = Vec::new();
    for class in &provider.spec.capabilities.network_classes {
        let arn = class
            .target
            .as_ref()
            .and_then(|t| t.get(LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY))
            .filter(|arn| banlieue_api::aws::is_regional_arn(arn));
        if arn.is_some() {
            usable.push(class.name.clone());
            continue;
        }
        problems.push(format!(
            "networkClass {}: no `{LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY}` connector ARN",
            class.name
        ));
    }
    (usable, problems)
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

/// The `Provider` status for what was read. Pure.
#[must_use]
pub fn compute_status(provider: &Provider, view: &RegionView, generation: i64) -> ProviderStatus {
    let caps = &provider.spec.capabilities;
    let lmvm = provider
        .spec
        .connection
        .lambda_microvms
        .clone()
        .unwrap_or_else(|| banlieue_api::banlieue::LambdaMicrovmsConnection {
            region: String::new(),
            role_arn: String::new(),
            architecture: Architecture::Arm64,
            sts_endpoint: None,
            service_quotas_endpoint: None,
            execution_role_arn: None,
            kms_key_arn: None,
            idle_policy: None,
            extra_tags: BTreeMap::new(),
            publisher: None,
        });
    let classes = check_classes(provider, &view.classes);
    let (networks, network_problems) = usable_networks(provider);
    let vm_classes = classes.usable.join(LIST_SEPARATOR);
    let (amd64, arm64) = match lmvm.architecture {
        Architecture::Amd64 => (vm_classes.clone(), String::new()),
        Architecture::Arm64 => (String::new(), vm_classes.clone()),
    };

    let name = failure_domain_name(&lmvm.region);
    let mut labels = provider.metadata.labels.clone().unwrap_or_default();
    labels.insert(LABEL_NAME.to_string(), name.clone());
    labels.insert(KEY_REGION.to_string(), lmvm.region.clone());
    let raw = BTreeMap::from([
        (KEY_REGION.to_string(), lmvm.region.clone()),
        (
            RAW_KEY_ENDPOINT.to_string(),
            provider.spec.connection.endpoint.clone(),
        ),
        (
            RAW_KEY_ARCHITECTURE.to_string(),
            architecture_name(&lmvm.architecture).to_string(),
        ),
        (RAW_KEY_VM_CLASSES.to_string(), vm_classes),
        (RAW_KEY_AMD64_VM_CLASSES.to_string(), amd64),
        (RAW_KEY_ARM64_VM_CLASSES.to_string(), arm64),
    ]);
    let capacity = view.headroom_mib().map(|mib| FailureDomainCapacity {
        memory_available_mi_b: Some(mib),
        ..FailureDomainCapacity::default()
    });
    let domains = if classes.usable.is_empty() {
        Vec::new()
    } else {
        vec![FailureDomain {
            name,
            labels,
            attributes: FailureDomainAttributes {
                available_storage_classes: Vec::new(),
                available_network_classes: networks,
                features: caps.features.clone(),
                raw,
                capacity,
            },
        }]
    };

    let mut problems = classes.problems;
    problems.extend(network_problems);

    let mut conditions = Vec::new();
    set_condition(
        &mut conditions,
        condition_types::PROVIDER_REACHABLE,
        condition_status::TRUE,
        reasons::RECONCILED,
        format!(
            "read {} in {}{}",
            view.headroom_mib().map_or_else(
                || "no quota".to_string(),
                |h| format!("a baseline-memory headroom of {h} MiB")
            ),
            lmvm.region,
            view.quota_note
                .as_deref()
                .map(|n| format!("; no capacity published: {n}"))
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
        zone_skips: Vec::new(),
    }
}

/// The status while the service throttles the provider: the last failure
/// domain, unchanged, with `Ready=False` (`Throttled`).
#[must_use]
pub fn throttled_status(prior: Option<&ProviderStatus>, generation: i64) -> ProviderStatus {
    let mut status = prior.cloned().unwrap_or_default();
    status.workload = None;
    status.zone_skips.clear();
    set_condition(
        &mut status.conditions,
        condition_types::READY,
        condition_status::FALSE,
        reasons::THROTTLED,
        format!(
            "Lambda MicroVMs throttled the quota read; retrying in {}s with the last failure domain",
            THROTTLED_REQUEUE.as_secs()
        ),
        generation,
    );
    status.observed_generation = Some(generation);
    status
}

/// The baseline-memory quota, MiB, and the memory in use, for `architecture`
/// under `quota`. `Ok((None, used, Some(why)))` when no quota code is
/// configured or Service Quotas has none; the memory in use is still read.
///
/// # Errors
/// Throttling, or a listing error: the caller publishes no fresh status
/// then.
pub async fn read_quota(
    api: &dyn LambdaMicrovmsApi,
    architecture: &Architecture,
    quota: &QuotaConfig,
) -> banlieue_aws::Result<(Option<u64>, u64, Option<String>)> {
    let used = used_baseline_mib(api, &aws_architecture(architecture)).await?;
    let Some(code) = quota.code_for(architecture) else {
        return Ok((
            None,
            used,
            Some(format!(
                "no baseline-memory quota code is configured for {}",
                architecture_name(architecture)
            )),
        ));
    };
    match api.service_quota(&quota.service_code, code).await {
        Ok(Some(q)) => Ok((
            Some(u64::from(q.whole_units()).saturating_mul(quota.unit_mib)),
            used,
            None,
        )),
        Ok(None) => Ok((
            None,
            used,
            Some(format!(
                "Service Quotas has no {code} for {}",
                quota.service_code
            )),
        )),
        Err(e) if e.is_throttled() => Err(e),
        Err(e) => {
            warn!(error = %e, "baseline-memory quota not read; no capacity published");
            Ok((None, used, Some(e.status_message())))
        }
    }
}

/// The shapes of the `VMClass`es `provider` maps, read from the cluster.
///
/// # Errors
/// A `kube` error other than not-found.
async fn read_classes(ctx: &Context, provider: &Provider) -> Result<ClassShapes> {
    let api: Api<VMClass> = Api::all(ctx.client.clone());
    let mut shapes = ClassShapes::new();
    for mapping in &provider.spec.capabilities.instance_sizes {
        let class = api.get_opt(&mapping.vm_class).await?;
        shapes.insert(
            mapping.vm_class.clone(),
            class.map(|c| (c.spec.hardware.cpus, c.spec.hardware.memory_mi_b)),
        );
    }
    Ok(shapes)
}

/// Reconcile one `Provider` of class `lambda-microvms`.
///
/// # Errors
/// [`Error`] only if the status patch or the class read fails; AWS and
/// identity failures are published as conditions instead.
pub async fn reconcile(provider: Arc<Provider>, ctx: Arc<Context>) -> Result<Action> {
    let name = provider.name_any();
    let namespace = provider.namespace().unwrap_or_default();
    let generation = provider.metadata.generation.unwrap_or(0);
    let span = tracing::info_span!("reconcile", kind = "Provider", %name, generation);
    let _enter = span.enter();

    if provider.spec.provider_class_ref.name != PROVIDER_CLASS_NAME || provider.spec.paused {
        return Ok(requeue_long());
    }
    info!(endpoint = %provider.spec.connection.endpoint, "reconciling lambda-microvms Provider");

    let api = match ctx.lambda.build(&provider).await {
        Ok(api) => api,
        Err(e) => {
            let status =
                unreachable_provider_status(generation, failure_reason(&e), e.status_message());
            patch_status(&ctx, &name, &namespace, provider.status.as_ref(), status).await?;
            return Ok(requeue_on_error());
        }
    };
    let architecture = lambda_connection(&provider.spec.connection)?
        .architecture
        .clone();
    let classes = read_classes(&ctx, &provider).await?;

    let read = read_quota(api.as_ref(), &architecture, &ctx.quota).await;
    let sustained = api.throttling_sustained();
    match read {
        Ok((quota_mib, used_mib, quota_note)) => {
            let view = RegionView {
                quota_mib,
                used_mib,
                quota_note,
                classes,
            };
            let mut status = compute_status(&provider, &view, generation);
            set_throttling_condition(&mut status.conditions, sustained, generation);
            patch_status(&ctx, &name, &namespace, provider.status.as_ref(), status).await?;
        }
        Err(e) if e.is_throttled() => {
            let mut status = throttled_status(provider.status.as_ref(), generation);
            set_throttling_condition(&mut status.conditions, sustained, generation);
            patch_status(&ctx, &name, &namespace, provider.status.as_ref(), status).await?;
            return Ok(Action::requeue(THROTTLED_REQUEUE));
        }
        Err(e) => {
            warn!(error = %e, "lambda-microvms Provider probe failed");
            let e = Error::Aws(e);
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
/// else on the slow cadence.
#[must_use]
pub fn provider_requeue(throttling_sustained: bool) -> Duration {
    if throttling_sustained {
        return THROTTLED_REQUEUE;
    }
    PROVIDER_REQUEUE
}

/// The MicroVM IDs `machines` record, in `status.microvmId` or in
/// `spec.providerID`, deleting machines included. Pure.
#[must_use]
pub fn recorded_ids(machines: &[LambdaMicrovmMachine]) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for m in machines {
        if let Some(id) = m.status.as_ref().and_then(|s| s.microvm_id.clone()) {
            ids.insert(id);
        }
        if let Some((_, id)) = m
            .spec
            .provider_id
            .as_deref()
            .and_then(parse_lambda_microvm_provider_id)
        {
            ids.insert(id.to_string());
        }
    }
    ids
}

/// The MicroVM ID of every `LambdaMicrovmMachine` this provider can see,
/// listed through its scope, the same API its machine watch uses.
async fn live_recorded_ids(ctx: &Context, home: &str) -> Result<BTreeSet<String>> {
    let api: Api<LambdaMicrovmMachine> = match ctx.scope() {
        Some(scope) => scope.api(&ctx.client),
        None => Api::namespaced(ctx.client.clone(), home),
    };
    let listed = api.list(&ListParams::default()).await?;
    Ok(recorded_ids(&listed.items))
}

/// One orphan sweep for the `Provider` `key` in `home`. Never fails the
/// reconcile: a failed machine listing skips the pass entirely, since every
/// MicroVM would then read as unrecorded.
async fn run_sweep(ctx: &Context, api: &dyn LambdaMicrovmsApi, home: &str, key: &str) {
    let recorded = match live_recorded_ids(ctx, home).await {
        Ok(recorded) => recorded,
        Err(e) => {
            warn!(error = %e, "orphan sweep skipped: cannot list LambdaMicrovmMachines");
            ctx.sweep_metrics.record_skipped(key);
            return;
        }
    };
    match sweep(api, key, &recorded, jiff::Timestamp::now()).await {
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
            warn!(error = %e, "orphan sweep skipped: cannot list the Provider's images or MicroVMs");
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
    apply_status(
        &api,
        name,
        FIELD_MANAGER_PROVIDER_LAMBDA_MICROVMS,
        &status,
        true,
    )
    .await?;
    Ok(())
}

#[cfg(test)]
#[path = "provider_tests.rs"]
mod provider_tests;
