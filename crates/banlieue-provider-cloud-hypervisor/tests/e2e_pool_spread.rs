// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! A pool across several Cloud Hypervisor hosts: spread, the scale
//! subresource, prompt scale-down and the spread report, end to end
//! (ADR-0046 Decisions 12 and 13, ADR-0182).
//!
//! `live_pool_scale.rs` (banlieue-controller) proves the same sentences
//! against an API server, with hand-written Provider status and nothing
//! behind it. This suite runs them on real hosts, where a member is a guest
//! unit, a tap and two directories, a failure domain's capacity is measured
//! by the provider, and "deleted" means the provider tore the guest down and
//! released its finalizer:
//!
//! 1. A pool with one warm member per host places one member on each, and
//!    reports every host in `status.failureDomains` with `Spread` `True`.
//! 2. `kubectl scale` (the scale subresource) sets `.spec.warmReplicas`, and
//!    reads `.status.available` back as the scale's replicas.
//! 3. A scale-down removes surplus members that are **still provisioning**
//!    at once, instead of after `provisioningTimeoutSeconds`, and their
//!    half-built guests leave the hosts. The pool waits on `GuestReady`, so
//!    use an image without banlieue's guest agent (a stock cloud image): its
//!    members then stay provisioning for as long as the case needs.
//! 4. A cordoned host is reported on the pool (`Spread` `False`,
//!    `DomainsExcluded`) and takes no member.
//! 5. Claims from one subject with `selection.strategy: Spread` (ADR-0135
//!    Decision 5) bind one member on each host before a second on any, with
//!    the pool refilled between claims so every host offers the same number
//!    of Ready members; the claim after that lands where the subject already
//!    holds one, and its `Bound` message says so.
//!
//! **Runs anywhere with a kubeconfig**: every assertion is on the API
//! objects, and a machine's deletion completes only once its provider has
//! removed the guest from its host. Each provider must serve one host with
//! one failure domain, and be `Ready`. Check the hosts afterwards for units
//! in the providers' guest uid range if you want the host-side proof too.
//!
//! ```sh
//! export KUBECONFIG=~/.kube/<cluster>.yaml
//! BANLIEUE_E2E_PROVIDERS=<p1>,<p2>,<p3>     # one per host, two or more
//! BANLIEUE_E2E_IMAGE=<vmimage>              # ready for every one of them
//! BANLIEUE_E2E_CLASS=<vmclass>              # served by every one of them
//!   cargo test -p banlieue-provider-cloud-hypervisor --test e2e_pool_spread \
//!     -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Optional:
//!
//! - `BANLIEUE_E2E_NAMESPACE`: default `banlieue-system`, the Providers'
//!   namespace.
//! - `BANLIEUE_E2E_USER_DATA`: a cloud-config file every member gets.
//! - `BANLIEUE_E2E_CLAIM_AS`: create the claims as this user
//!   (impersonation), so a cluster running the claim subject policy checks a
//!   real subject. Pair it with `BANLIEUE_E2E_SUBJECT_ID` (the raw subject)
//!   and, if the policy's allowlist differs, `BANLIEUE_E2E_ISSUER`, as in
//!   `e2e_pool_claim.rs`.
//!
//! Or `make ch-pool-spread-e2e`.
//!
//! `--test-threads=1` matters: the cordon test changes a Provider's labels,
//! which the other tests' pools would see. Every run names its objects with a
//! unique prefix, removes exactly those, and uncordons the host it cordoned,
//! including after a failure.

mod common;

use common::{condition_true, required, wait_for_logged as wait_for};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use banlieue_api::banlieue::{
    LABEL_POOL, LABEL_UNSCHEDULABLE, PoolFailureDomain, Provider, VMImage, VirtualMachine,
    VirtualMachineClaim, VirtualMachinePool, pool_condition_reasons, pool_condition_types,
};
use banlieue_api::common::condition_types;
use banlieue_api::infrastructure::CloudHypervisorMachine;
use futures::FutureExt as _;
use k8s_openapi::api::core::v1::ConfigMap;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kube::api::{Api, DeleteParams, ListParams, Patch, PatchParams, PostParams};
use kube::{Client, ResourceExt};
use serde_json::json;

/// A member is a clone of a `BackingFile` image and a VMM unit: seconds on
/// an XFS reflink store. Generous for a slow first boot on a busy host.
const PROVISION_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Teardown crosses two finalizers and a unit stop; 5 to 6 s observed for one
/// machine.
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// How long a scale-down may take to delete a provisioning surplus member.
/// Before ADR-0046 Decision 12 it took `provisioningTimeoutSeconds`; one
/// minute is a few reconciles, and thirty times shorter than the timeout.
const SCALE_DOWN_DEADLINE: Duration = Duration::from_secs(60);
/// Spelled out rather than defaulted, so the gap between it and
/// [`SCALE_DOWN_DEADLINE`] is visible here.
const MEMBER_PROVISIONING_TIMEOUT_SECS: u64 = 1800;
const POLL: Duration = Duration::from_secs(5);
/// How often the scale-down case checks for the surplus to go: often
/// enough that the time it reports is the controller's, not the poll's.
const FAST_POLL: Duration = Duration::from_millis(250);
/// Warm members the scale tests shrink to.
const SCALED_DOWN: u32 = 1;
/// Fewest hosts a spread means anything across.
const MIN_HOSTS: usize = 2;
const DEFAULT_NAMESPACE: &str = "banlieue-system";
const USER_DATA_KEY: &str = "user-data";
/// The label a Cloud Hypervisor provider puts on its failure domain.
const DOMAIN_NAME_LABEL: &str = "name";
const UNSCHEDULABLE_TRUE: &str = "true";
/// `spec.readiness` values.
const INFRASTRUCTURE_READY: &str = "InfrastructureReady";
const GUEST_READY: &str = "GuestReady";
/// Warm members per host in the claim case: two, so a host still offers a
/// Ready member after the subject has taken one there (the pool spreads
/// them, but only best effort).
const CLAIM_WARM_PER_HOST: u32 = 2;
/// How long a claim waits for a member. Every member is Ready before the
/// claim is made, so a bind is one reconcile.
const BIND_TIMEOUT: Duration = Duration::from_secs(2 * 60);
const CLAIM_TTL_SECS: u64 = 3600;
/// Claim subject and issuer when `BANLIEUE_E2E_SUBJECT_ID` and
/// `BANLIEUE_E2E_ISSUER` are unset (the claim policy's placeholder issuer).
const DEFAULT_SUBJECT_ID: &str = "e2e-subject-5f1a9c3d";
const DEFAULT_ISSUER: &str = "https://issuer.example.com";
const STRATEGY_SPREAD: &str = "Spread";
/// What the `Bound` message says when the subject already held a member in
/// the chosen domain (`claim_plan.rs::bound_message`).
const ALREADY_HOLDS: &str = "the subject already holds";

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

struct Settings {
    providers: Vec<String>,
    image: String,
    class: String,
    namespace: String,
    user_data: Option<String>,
}

fn settings() -> Settings {
    let providers: Vec<String> = required("BANLIEUE_E2E_PROVIDERS")
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(String::from)
        .collect();
    assert!(
        providers.len() >= MIN_HOSTS,
        "BANLIEUE_E2E_PROVIDERS names {} Provider(s); a spread needs at least {MIN_HOSTS}",
        providers.len()
    );
    let user_data = std::env::var("BANLIEUE_E2E_USER_DATA").ok().map(|p| {
        std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("BANLIEUE_E2E_USER_DATA {p}: {e}"))
    });
    Settings {
        providers,
        image: required("BANLIEUE_E2E_IMAGE"),
        class: required("BANLIEUE_E2E_CLASS"),
        namespace: std::env::var("BANLIEUE_E2E_NAMESPACE")
            .unwrap_or_else(|_| DEFAULT_NAMESPACE.into()),
        user_data,
    }
}

fn hosts(s: &Settings) -> u32 {
    u32::try_from(s.providers.len()).expect("a handful of hosts")
}

fn condition<'a>(conditions: &'a [Condition], kind: &str) -> Option<&'a Condition> {
    conditions.iter().find(|c| c.type_ == kind)
}

/// `wait_for` that reports failure instead of panicking: teardown must
/// finish its remaining steps even when one of them times out.
async fn wait_for_opt<F, Fut>(what: &str, timeout: Duration, mut check: F) -> Option<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<()>>,
{
    let deadline = Instant::now() + timeout;
    loop {
        if check().await.is_some() {
            eprintln!("  ✓ {what}");
            return Some(());
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(POLL).await;
    }
}

// ---------------------------------------------------------------------------
// One run's objects
// ---------------------------------------------------------------------------

/// A member as the suite sees it: where it was placed and which readiness
/// conditions it has reached (a pool counts it as provisioning until the one
/// its `spec.readiness` names).
#[derive(Debug, Clone)]
struct Member {
    name: String,
    provider: Option<String>,
    infrastructure_ready: bool,
    guest_ready: bool,
    deleting: bool,
}

/// One run's objects, in the Providers' namespace, isolated by name prefix.
struct Scratch {
    client: Client,
    s: Settings,
    prefix: String,
    /// The Provider this run cordoned, to uncordon in teardown.
    cordoned: std::sync::Mutex<Option<String>>,
    /// The claims this run made, released first in teardown: a claimed
    /// member outlives its pool.
    claims: std::sync::Mutex<Vec<String>>,
}

impl Scratch {
    async fn new(label: &str) -> Self {
        let s = settings();
        let client = Client::try_default()
            .await
            .expect("no reachable cluster: set KUBECONFIG");
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after the epoch")
            .subsec_nanos();
        let prefix = format!("e2e-spread-{label}-{:x}{nanos:x}", std::process::id());
        eprintln!(
            "  namespace: {}, prefix: {prefix}, hosts: {}",
            s.namespace,
            s.providers.join(", ")
        );
        Self {
            client,
            s,
            prefix,
            cordoned: std::sync::Mutex::new(None),
            claims: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn name(&self, what: &str) -> String {
        format!("{}-{what}", self.prefix)
    }

    fn api<K>(&self) -> Api<K>
    where
        K: kube::Resource<Scope = k8s_openapi::NamespaceResourceScope>,
        <K as kube::Resource>::DynamicType: Default,
    {
        Api::namespaced(self.client.clone(), &self.s.namespace)
    }

    /// Fail in seconds, with a clear message, on a fixture that cannot work.
    async fn require_fixture(&self) {
        let image = Api::<VMImage>::all(self.client.clone())
            .get(&self.s.image)
            .await
            .unwrap_or_else(|e| panic!("VMImage {}: {e}", self.s.image));
        for name in &self.s.providers {
            let p = self
                .api::<Provider>()
                .get_opt(name)
                .await
                .expect("reading Providers")
                .unwrap_or_else(|| {
                    panic!(
                        "Provider {name} not found in namespace {}; set \
                         BANLIEUE_E2E_NAMESPACE to where it lives",
                        self.s.namespace
                    )
                });
            assert!(
                !p.labels()
                    .get(LABEL_UNSCHEDULABLE)
                    .is_some_and(|v| v == UNSCHEDULABLE_TRUE),
                "Provider {name} is cordoned ({LABEL_UNSCHEDULABLE}); a previous run may have \
                 been killed before its teardown. Remove the label and run again."
            );
            let st = p.status.as_ref();
            assert!(
                st.is_some_and(|st| condition_true(&st.conditions, "Ready")),
                "Provider {name} is not Ready; this suite tests pools, not the install"
            );
            let domains = st.map_or(0, |st| st.failure_domains.len());
            assert_eq!(
                domains, 1,
                "Provider {name} reports {domains} failure domains; the suite counts one \
                 failure domain per host"
            );
            assert!(
                image.status.as_ref().is_some_and(|st| st
                    .per_provider
                    .iter()
                    .any(|r| &r.provider_name == name && r.ready)),
                "VMImage {} is not ready for Provider {name}",
                self.s.image
            );
        }
        eprintln!(
            "  ✓ {} Providers Ready with one failure domain each, VMImage {} ready for all",
            self.s.providers.len(),
            self.s.image
        );
    }

    async fn members(&self, pool: &str) -> Vec<Member> {
        self.api::<VirtualMachine>()
            .list(&ListParams::default().labels(&format!("{LABEL_POOL}={pool}")))
            .await
            .map(|l| {
                l.into_iter()
                    .map(|vm| Member {
                        name: vm.name_any(),
                        deleting: vm.metadata.deletion_timestamp.is_some(),
                        provider: vm
                            .status
                            .as_ref()
                            .and_then(|st| st.scheduled.as_ref())
                            .map(|p| p.provider_name.clone()),
                        infrastructure_ready: vm.status.as_ref().is_some_and(|st| {
                            condition_true(&st.conditions, condition_types::INFRASTRUCTURE_READY)
                        }),
                        guest_ready: vm.status.as_ref().is_some_and(|st| {
                            condition_true(&st.conditions, condition_types::GUEST_READY)
                        }),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn live_members(&self, pool: &str) -> Vec<Member> {
        self.members(pool)
            .await
            .into_iter()
            .filter(|m| !m.deleting)
            .collect()
    }

    async fn pool(&self, pool: &str) -> Option<VirtualMachinePool> {
        self.api::<VirtualMachinePool>().get_opt(pool).await.ok()?
    }

    async fn make_pool(&self, pool: &str, warm: u32, max: u32, readiness: &str) {
        // Every Provider in the namespace is a candidate: the suite's hosts
        // are selected by their failure domains' `name` label, which a Cloud
        // Hypervisor provider sets to the Provider's name.
        let mut template = json!({
            "classRef": { "name": self.s.class },
            "imageRef": { "name": self.s.image },
            "placement": {
                "failureDomainSelector": { "matchExpressions": [{
                    "key": DOMAIN_NAME_LABEL, "operator": "In", "values": self.s.providers,
                }]}
            },
            "desiredPowerState": "PoweredOn",
            "migrationPolicy": "never",
        });
        if let Some(data) = &self.s.user_data {
            let cm: ConfigMap = serde_json::from_value(json!({
                "metadata": { "name": pool },
                "data": { USER_DATA_KEY: data },
            }))
            .expect("user-data ConfigMap");
            self.api::<ConfigMap>()
                .create(&PostParams::default(), &cm)
                .await
                .expect("create user-data ConfigMap");
            template["userData"] = json!({ "configMapRef": { "name": pool } });
        }
        let obj: VirtualMachinePool = serde_json::from_value(json!({
            "apiVersion": "banlieue.io/v1alpha1",
            "kind": "VirtualMachinePool",
            "metadata": { "name": pool },
            "spec": {
                "warmReplicas": warm,
                "maxReplicas": max,
                "maxSurge": warm,
                "provisioningTimeoutSeconds": MEMBER_PROVISIONING_TIMEOUT_SECS,
                "readiness": readiness,
                "template": { "spec": template },
            },
        }))
        .expect("pool fixture");
        self.api::<VirtualMachinePool>()
            .create(&PostParams::default(), &obj)
            .await
            .expect("create pool");
    }

    /// `kubectl scale vmpool <pool> --replicas=<n>`, through the subresource.
    async fn scale(&self, pool: &str, replicas: u32) {
        self.api::<VirtualMachinePool>()
            .patch_scale(
                pool,
                &PatchParams::default(),
                &Patch::Merge(json!({ "spec": { "replicas": replicas } })),
            )
            .await
            .expect("patch the pool's scale subresource");
    }

    /// Wait for `Warm=True` with exactly `warm` live members, all available.
    async fn wait_warm(&self, pool: &str, warm: u32, what: &str) {
        wait_for(POLL, what, PROVISION_TIMEOUT, || async {
            let st = self.pool(pool).await?.status?;
            let warm_now = condition_true(&st.conditions, pool_condition_types::WARM);
            let live = self.live_members(pool).await.len();
            (warm_now && st.available == warm && live == warm as usize).then_some(())
        })
        .await;
    }

    /// Wait until no `CloudHypervisorMachine` of `names` is left: its
    /// provider has torn the guest down and released the finalizer.
    async fn wait_machines_gone(&self, names: &[String], what: &str) {
        wait_for(POLL, what, TEARDOWN_TIMEOUT, || async {
            for n in names {
                if self
                    .api::<CloudHypervisorMachine>()
                    .get_opt(n)
                    .await
                    .ok()?
                    .is_some()
                {
                    return None;
                }
            }
            Some(())
        })
        .await;
    }

    /// Create a `Spread` claim on `pool` for the suite's one subject.
    async fn make_claim(&self, claim: &str, pool: &str) {
        let obj: VirtualMachineClaim = serde_json::from_value(json!({
            "apiVersion": "banlieue.io/v1alpha1",
            "kind": "VirtualMachineClaim",
            "metadata": { "name": claim },
            "spec": {
                "poolRef": { "name": pool },
                "selection": { "strategy": STRATEGY_SPREAD },
                "subject": {
                    "issuer": std::env::var("BANLIEUE_E2E_ISSUER")
                        .unwrap_or_else(|_| DEFAULT_ISSUER.into()),
                    "id": std::env::var("BANLIEUE_E2E_SUBJECT_ID")
                        .unwrap_or_else(|_| DEFAULT_SUBJECT_ID.into()),
                },
                "ttlSeconds": CLAIM_TTL_SECS,
            },
        }))
        .expect("claim fixture");
        let claims: Api<VirtualMachineClaim> =
            Api::namespaced(self.claim_client().await, &self.s.namespace);
        claims
            .create(&PostParams::default(), &obj)
            .await
            .expect("create claim");
        self.claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(claim.to_string());
    }

    /// The client claims are created with: `BANLIEUE_E2E_CLAIM_AS`
    /// impersonated when set. Reads and teardown stay on the admin client.
    async fn claim_client(&self) -> Client {
        let Ok(user) = std::env::var("BANLIEUE_E2E_CLAIM_AS") else {
            return self.client.clone();
        };
        let mut config = kube::Config::infer().await.expect("kubeconfig");
        config.auth_info.impersonate = Some(user);
        Client::try_from(config).expect("impersonating client")
    }

    /// Wait for `claim` to be `Bound`, and return its member's Provider and
    /// the `Bound` message.
    async fn wait_bound(&self, claim: &str) -> (String, String) {
        let (member, message) =
            wait_for(POLL, "the claim to bind a member", BIND_TIMEOUT, || async {
                let st = self
                    .api::<VirtualMachineClaim>()
                    .get(claim)
                    .await
                    .ok()?
                    .status?;
                let bound = condition(&st.conditions, pool_condition_types::BOUND)?;
                if bound.status != "True" {
                    return None;
                }
                Some((st.virtual_machine_ref?.name, bound.message.clone()))
            })
            .await;
        let provider = self
            .api::<VirtualMachine>()
            .get(&member)
            .await
            .ok()
            .and_then(|vm| vm.status?.scheduled)
            .map(|p| p.provider_name)
            .unwrap_or_else(|| panic!("claimed member {member} has no status.scheduled"));
        (provider, message)
    }

    /// Wait for `Warm=True` with `warm` members available, however many
    /// claimed members the pool also holds.
    async fn wait_refilled(&self, pool: &str, warm: u32, what: &str) {
        wait_for(POLL, what, PROVISION_TIMEOUT, || async {
            let st = self.pool(pool).await?.status?;
            (condition_true(&st.conditions, pool_condition_types::WARM) && st.available >= warm)
                .then_some(())
        })
        .await;
    }

    async fn set_cordon(&self, provider: &str, on: bool) {
        let value = if on {
            json!(UNSCHEDULABLE_TRUE)
        } else {
            json!(null)
        };
        self.api::<Provider>()
            .patch(
                provider,
                &PatchParams::default(),
                &Patch::Merge(json!({ "metadata": { "labels": { LABEL_UNSCHEDULABLE: value } } })),
            )
            .await
            .unwrap_or_else(|e| panic!("label Provider {provider}: {e}"));
        *self
            .cordoned
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = on.then(|| provider.to_string());
    }

    /// Delete this run's objects, uncordon what it cordoned, and report any
    /// machine that outlived its member.
    async fn teardown(&self, pool: &str) {
        eprintln!("  tearing down {}", self.prefix);
        let cordoned = self
            .cordoned
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(p) = cordoned {
            self.set_cordon(&p, false).await;
            eprintln!("  ✓ uncordoned {p}");
        }
        let claims = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for c in &claims {
            let _ = self
                .api::<VirtualMachineClaim>()
                .delete(c, &DeleteParams::default())
                .await;
        }
        let names: Vec<String> = self
            .members(pool)
            .await
            .into_iter()
            .map(|m| m.name)
            .collect();
        let _ = self
            .api::<VirtualMachinePool>()
            .delete(pool, &DeleteParams::background())
            .await;
        let _ = self
            .api::<ConfigMap>()
            .delete(pool, &DeleteParams::default())
            .await;
        let gone = wait_for_opt(
            "every member and machine to be deleted",
            TEARDOWN_TIMEOUT,
            || {
                let names = names.clone();
                async move {
                    if !self.members(pool).await.is_empty() {
                        return None;
                    }
                    for n in &names {
                        if self
                            .api::<CloudHypervisorMachine>()
                            .get_opt(n)
                            .await
                            .ok()?
                            .is_some()
                        {
                            return None;
                        }
                    }
                    Some(())
                }
            },
        )
        .await;
        if gone.is_none() {
            eprintln!(
                "  ⚠ LEFT BEHIND: members {:?}; check the hosts for their guests",
                self.members(pool).await
            );
        }
    }
}

/// Run `case`, then tear down whatever it left, then re-raise its panic.
async fn run<F>(s: &Scratch, pool: &str, case: F)
where
    F: std::future::Future<Output = ()>,
{
    let result = std::panic::AssertUnwindSafe(case).catch_unwind().await;
    s.teardown(pool).await;
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
}

fn domains_by_provider(domains: &[PoolFailureDomain]) -> BTreeMap<String, &PoolFailureDomain> {
    domains.iter().map(|d| (d.provider.clone(), d)).collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// One warm member per host lands one on each host, every host is reported
/// schedulable, and `kubectl scale` both reads and shrinks the pool.
#[tokio::test]
#[ignore = "needs Cloud Hypervisor hosts running banlieue: see the module docs"]
async fn a_pool_places_one_member_per_host_and_scales_through_the_subresource() {
    let s = Scratch::new("spread").await;
    s.require_fixture().await;
    let pool = s.name("pool");
    run(&s, &pool, spread_case(&s, &pool)).await;
}

async fn spread_case(s: &Scratch, pool: &str) {
    let n = hosts(&s.s);
    let start = Instant::now();
    s.make_pool(pool, n, n + 1, INFRASTRUCTURE_READY).await;
    s.wait_warm(pool, n, "the pool to reach Warm with one member per host")
        .await;
    let warm_up = start.elapsed();

    // --- one member on each host --------------------------------------------
    let members = s.live_members(pool).await;
    let placed: BTreeSet<String> = members.iter().filter_map(|m| m.provider.clone()).collect();
    let wanted: BTreeSet<String> = s.s.providers.iter().cloned().collect();
    assert_eq!(
        placed, wanted,
        "members are not spread one per host: {members:?}"
    );
    eprintln!("  ✓ one warm member on each of {n} hosts");

    // --- the spread report ---------------------------------------------------
    let st = s
        .pool(pool)
        .await
        .and_then(|p| p.status)
        .expect("pool status");
    let domains = domains_by_provider(&st.failure_domains);
    for p in &s.s.providers {
        let d = domains
            .get(p)
            .unwrap_or_else(|| panic!("status.failureDomains has no entry for {p}: {domains:?}"));
        assert!(d.schedulable, "{p} reported unschedulable: {d:?}");
        assert_eq!(d.members, 1, "{p} should hold one member: {d:?}");
    }
    let spread = condition(&st.conditions, pool_condition_types::SPREAD)
        .expect("the pool has a Spread condition");
    assert_eq!(
        (spread.status.as_str(), spread.reason.as_str()),
        ("True", pool_condition_reasons::ALL_DOMAINS_SCHEDULABLE),
        "Spread: {spread:?}"
    );
    eprintln!("  ✓ status.failureDomains lists every host, Spread=True AllDomainsSchedulable");

    // --- the scale subresource reads the pool --------------------------------
    let scale = s
        .api::<VirtualMachinePool>()
        .get_scale(pool)
        .await
        .expect("get the pool's scale subresource");
    assert_eq!(
        scale.spec.and_then(|sp| sp.replicas),
        Some(i32::try_from(n).unwrap())
    );
    assert_eq!(
        scale.status.map(|st| st.replicas),
        Some(i32::try_from(n).unwrap())
    );

    // --- and shrinks it ------------------------------------------------------
    let before: BTreeSet<String> = members.iter().map(|m| m.name.clone()).collect();
    s.scale(pool, SCALED_DOWN).await;
    let warm = s
        .pool(pool)
        .await
        .map(|p| p.spec.warm_replicas)
        .expect("pool");
    assert_eq!(
        warm, SCALED_DOWN,
        "the scale subresource writes .spec.warmReplicas"
    );
    s.wait_warm(pool, SCALED_DOWN, "the pool to shrink to one warm member")
        .await;
    let kept: BTreeSet<String> = s
        .live_members(pool)
        .await
        .into_iter()
        .map(|m| m.name)
        .collect();
    let removed: Vec<String> = before.difference(&kept).cloned().collect();
    s.wait_machines_gone(&removed, "the removed members' guests to leave their hosts")
        .await;

    eprintln!(
        "\n  RESULT hosts={n} warm-up({n} members)={}s\n",
        warm_up.as_secs()
    );
}

/// A scale-down that lands while members are still provisioning deletes the
/// surplus at once, not after `provisioningTimeoutSeconds`.
#[tokio::test]
#[ignore = "needs Cloud Hypervisor hosts running banlieue: see the module docs"]
async fn a_scale_down_deletes_provisioning_members_without_waiting_for_the_timeout() {
    let s = Scratch::new("shrink").await;
    s.require_fixture().await;
    let pool = s.name("pool");
    run(&s, &pool, shrink_case(&s, &pool)).await;
}

async fn shrink_case(s: &Scratch, pool: &str) {
    let n = hosts(&s.s);
    // `GuestReady`, so the members stay provisioning for the whole case. On
    // `InfrastructureReady` they are ready seconds after placement, and a
    // controller that kept provisioning surplus until the timeout would pass
    // anyway: by the time it looks, the surplus is ready, and ready surplus
    // was always removed. An image without banlieue's guest agent never
    // reports `GuestReady`; one with it may, which the snapshot check below
    // catches.
    s.make_pool(pool, n, n + 1, GUEST_READY).await;

    // Patch once every member's guest is running on its host (its machine
    // infrastructure-ready) but none is guest-ready: the surplus is then a
    // set of real, half-built guests, which is what the scale-down must
    // tear down, rather than members that never reached a host.
    wait_for(
        POLL,
        "every member's guest to be running",
        PROVISION_TIMEOUT,
        || async {
            let live = s.live_members(pool).await;
            (live.len() == n as usize && live.iter().all(|m| m.infrastructure_ready)).then_some(())
        },
    )
    .await;
    s.scale(pool, SCALED_DOWN).await;
    let patched = Instant::now();
    let snapshot = s.live_members(pool).await;
    let provisioning: BTreeSet<String> = snapshot
        .iter()
        .filter(|m| !m.guest_ready)
        .map(|m| m.name.clone())
        .collect();
    let running = snapshot.iter().filter(|m| m.infrastructure_ready).count();
    eprintln!(
        "  scaled {n} -> {SCALED_DOWN} with {} of {n} members still provisioning \
         ({running} with a running guest)",
        provisioning.len()
    );
    assert!(
        provisioning.len() > SCALED_DOWN as usize,
        "too few members were still provisioning when the scale-down landed ({snapshot:?}); \
         the case needs a surplus that is not ready yet. Rerun, or use a slower image."
    );

    let survivors = wait_for(
        FAST_POLL,
        "the surplus to be deleted",
        SCALE_DOWN_DEADLINE,
        || async {
            let live = s.live_members(pool).await;
            (live.len() == SCALED_DOWN as usize).then_some(live)
        },
    )
    .await;
    let took = patched.elapsed();
    let kept: BTreeSet<String> = survivors.iter().map(|m| m.name.clone()).collect();
    let removed: Vec<String> = snapshot
        .iter()
        .map(|m| m.name.clone())
        .filter(|name| !kept.contains(name))
        .collect();
    let removed_provisioning = removed.iter().filter(|m| provisioning.contains(*m)).count();
    assert!(
        removed_provisioning > 0,
        "no member deleted by the scale-down was provisioning: removed {removed:?}, \
         provisioning {provisioning:?}"
    );
    eprintln!(
        "  ✓ {} surplus member(s) deleted {}s after the scale-down ({removed_provisioning} \
         still provisioning), against a {MEMBER_PROVISIONING_TIMEOUT_SECS}s timeout",
        removed.len(),
        took.as_secs()
    );
    s.wait_machines_gone(&removed, "the surplus guests to leave their hosts")
        .await;
    let still_provisioning: Vec<String> = s
        .live_members(pool)
        .await
        .into_iter()
        .filter(|m| !m.guest_ready)
        .map(|m| m.name)
        .collect();
    assert_eq!(
        still_provisioning.len(),
        SCALED_DOWN as usize,
        "the scale-down should keep {SCALED_DOWN} member, still provisioning: {still_provisioning:?}"
    );
}

/// A cordoned host is named on the pool and takes none of its members.
#[tokio::test]
#[ignore = "needs Cloud Hypervisor hosts running banlieue: see the module docs"]
async fn a_cordoned_host_is_reported_on_the_pool_and_takes_no_member() {
    let s = Scratch::new("cordon").await;
    s.require_fixture().await;
    let pool = s.name("pool");
    run(&s, &pool, cordon_case(&s, &pool)).await;
}

async fn cordon_case(s: &Scratch, pool: &str) {
    let n = hosts(&s.s);
    let cordoned = s.s.providers[0].clone();
    s.set_cordon(&cordoned, true).await;
    let open = n - 1;
    s.make_pool(pool, open, n + 1, INFRASTRUCTURE_READY).await;

    let spread = wait_for(
        POLL,
        "Spread=False DomainsExcluded",
        TEARDOWN_TIMEOUT,
        || async {
            let st = s.pool(pool).await?.status?;
            let c = condition(&st.conditions, pool_condition_types::SPREAD)?.clone();
            (c.status == "False" && c.reason == pool_condition_reasons::DOMAINS_EXCLUDED)
                .then_some((c, st.failure_domains))
        },
    )
    .await;
    let (condition, domains) = spread;
    assert!(
        condition.message.contains(&cordoned),
        "the Spread message should name the cordoned host {cordoned}: {condition:?}"
    );
    let by_provider = domains_by_provider(&domains);
    let d = by_provider
        .get(&cordoned)
        .unwrap_or_else(|| panic!("status.failureDomains has no entry for {cordoned}"));
    assert!(
        !d.schedulable,
        "{cordoned} is cordoned but reported schedulable: {d:?}"
    );
    eprintln!(
        "  ✓ Spread=False DomainsExcluded; {cordoned}: {}",
        d.message.as_deref().unwrap_or("(no message)")
    );

    s.wait_warm(pool, open, "the pool to reach Warm on the other hosts")
        .await;
    let members = s.live_members(pool).await;
    assert!(
        members
            .iter()
            .all(|m| m.provider.as_deref() != Some(cordoned.as_str())),
        "a member was placed on the cordoned host {cordoned}: {members:?}"
    );
    let placed: BTreeSet<String> = members.iter().filter_map(|m| m.provider.clone()).collect();
    assert_eq!(
        placed.len(),
        open as usize,
        "the open hosts should hold one member each: {members:?}"
    );
    eprintln!("  ✓ {open} members on the {open} open hosts, none on {cordoned}");
}

/// Claims from one subject with the `Spread` strategy take one member on
/// each host before a second on any (ADR-0135 Decision 5), and the claim
/// after that says it landed where the subject already holds one.
#[tokio::test]
#[ignore = "needs Cloud Hypervisor hosts running banlieue: see the module docs"]
async fn spread_claims_from_one_subject_take_one_member_per_host_first() {
    let s = Scratch::new("claim").await;
    s.require_fixture().await;
    let pool = s.name("pool");
    run(&s, &pool, claim_spread_case(&s, &pool)).await;
}

async fn claim_spread_case(s: &Scratch, pool: &str) {
    let n = hosts(&s.s);
    let warm = n * CLAIM_WARM_PER_HOST;
    // Room for the warm set plus every claim this case makes, so a refill
    // is never held back by `maxReplicas`.
    let claims = n + 1;
    s.make_pool(pool, warm, warm + claims + 1, INFRASTRUCTURE_READY)
        .await;
    s.wait_warm(
        pool,
        warm,
        "the pool to reach Warm with two members per host",
    )
    .await;
    let per_host: BTreeMap<String, usize> = s
        .live_members(pool)
        .await
        .iter()
        .filter_map(|m| m.provider.clone())
        .fold(BTreeMap::new(), |mut acc, p| {
            *acc.entry(p).or_insert(0) += 1;
            acc
        });
    // The pool's own spread is not under test here: ADR-0098 admits a
    // best-effort fallback when two listings see different capacity, and a
    // claim needs only one Ready member on each host it has not used yet.
    assert!(
        s.s.providers
            .iter()
            .all(|p| per_host.get(p).copied().unwrap_or(0) >= 1),
        "every host should offer a Ready member: {per_host:?}"
    );
    eprintln!("  ✓ warm members per host: {per_host:?}");

    // --- one claim per host --------------------------------------------------
    let mut held: BTreeSet<String> = BTreeSet::new();
    for i in 0..n {
        let claim = s.name(&format!("claim-{i}"));
        s.make_claim(&claim, pool).await;
        let (provider, message) = s.wait_bound(&claim).await;
        assert!(
            message.contains(&format!("by {STRATEGY_SPREAD}")) && message.contains(&provider),
            "the Bound message should name the strategy and the domain: {message}"
        );
        assert!(
            !message.contains(ALREADY_HOLDS),
            "claim {i} went to a host where the subject already holds a member: {message}"
        );
        assert!(
            held.insert(provider.clone()),
            "claim {i} landed on {provider}, where the subject already holds a member \
             ({held:?}): {message}"
        );
        eprintln!("  ✓ claim {i} bound on {provider}: {message}");
        // Every host offers the same Ready count again before the next
        // claim, so a strategy blind to the subject has no reason to avoid
        // the hosts already used.
        s.wait_refilled(pool, warm, "the pool to refill").await;
    }
    let wanted: BTreeSet<String> = s.s.providers.iter().cloned().collect();
    assert_eq!(held, wanted, "the subject should hold one member per host");

    // --- the next one has to double up, and says so -------------------------
    let claim = s.name(&format!("claim-{n}"));
    s.make_claim(&claim, pool).await;
    let (provider, message) = s.wait_bound(&claim).await;
    assert!(
        message.contains(&format!("{ALREADY_HOLDS} 1 member(s)")),
        "claim {n} had to land where the subject holds one; its message should say so: {message}"
    );
    eprintln!("  ✓ claim {n} bound on {provider}, where the subject already held one: {message}");
}
