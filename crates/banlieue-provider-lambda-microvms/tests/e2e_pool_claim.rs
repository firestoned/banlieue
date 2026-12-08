// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Roadmap 25 phase F: a `VirtualMachinePool` of Lambda MicroVMs, end to end
//! against a real cluster and a real AWS account (ADR-0169 Decision 8).
//!
//! Two cases, each with its own pool:
//!
//! - **warm, claim, release, refill.** The pool warms two members, each one
//!   `RUNNING` MicroVM with an `expiresAt` and its endpoint as an
//!   `ExternalDNS` address. A claim whose TTL is longer than any MicroVM can
//!   live waits with `NoMemberAvailable`, exactly as for an empty pool. A
//!   claim with a short TTL binds a member, and its status carries the
//!   member's endpoint, the one the account reports. The pool refills with a
//!   new member, and releasing the claim terminates the claimed MicroVM.
//! - **recycled before expiry.** A pool whose `minRemainingLifetimeSeconds`
//!   is the MicroVM's maximum duration less [`RECYCLE_AFTER_SECS`] recycles
//!   each warm member that long after it starts: the trick that makes the
//!   eight-hour lifetime observable in minutes. Every first-generation
//!   member is replaced while the pool keeps (or returns to) `Warm`, and its
//!   MicroVM is terminated.
//!
//! Everything in the account is checked from outside banlieue by a
//! read-only observer, as in `tests/e2e_machine.rs`: `GetMicrovm` by the ID
//! each machine records, `ListMicrovms` by the image. The controller and the
//! provider run however the cluster runs them (installed by the operator, or
//! local binaries against a kind cluster).
//!
//! Assumes banlieue is installed: the `Provider` `Ready`, a `VMImage` ready
//! for it and a `VMClass` it maps. `#[ignore]`d: running it is an explicit
//! request, and a missing setting, an unreachable cluster or a refused AWS
//! call fails, never skips.
//!
//! **Cost guard (ADR-0158 Decision 8).** Before creating anything, each case
//! lists the MicroVMs of `BANLIEUE_E2E_IMAGE_ARN` that are not ending and
//! that no `LambdaMicrovmMachine` in the cluster records, and fails naming
//! each one. It never deletes what it finds, and it deletes nothing it did
//! not create (its pools and claims; the controller and the provider do the
//! rest). A case runs at most four MicroVMs at once, for some minutes.
//!
//! ```sh
//! export KUBECONFIG=~/.kube/<cluster>.yaml   # or BANLIEUE_E2E_KUBE_CONTEXT=<context>
//! BANLIEUE_E2E_PROVIDER=lmvm-cc \
//! BANLIEUE_E2E_IMAGE=sandbox \
//! BANLIEUE_E2E_CLASS=sandbox-small \
//! BANLIEUE_E2E_IMAGE_ARN=arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-2048 \
//! AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... AWS_SESSION_TOKEN=... \
//!   cargo test -p banlieue-provider-lambda-microvms --test e2e_pool_claim \
//!     -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The observer's credentials are a session (the three `AWS_*` keys above)
//! or a role to assume by web identity (`AWS_ROLE_ARN` and
//! `AWS_WEB_IDENTITY_TOKEN_FILE`). It needs `lambda:GetMicrovm` and
//! `lambda:ListMicrovms`, nothing else. The region is the `Provider`'s.
//!
//! Optional: `BANLIEUE_E2E_PROVIDER_NAMESPACE` (default `banlieue-system`),
//! `BANLIEUE_E2E_NAMESPACE` (default the `Provider`'s),
//! `BANLIEUE_E2E_ISSUER` and `BANLIEUE_E2E_SUBJECT_ID` (the claim subject).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use banlieue_api::banlieue::{
    ClaimPhase, LABEL_CLAIM, LABEL_POOL, Provider, VirtualMachine, VirtualMachineClaim,
    VirtualMachinePool, pool_condition_reasons, pool_condition_types,
};
use banlieue_api::common::{MachineAddressType, condition_types};
use banlieue_api::infrastructure::lambda_microvm_machine::MAX_MAXIMUM_DURATION_SECONDS;
use banlieue_api::infrastructure::{LAMBDA_MICROVMS_PROVIDER_CLASS, LambdaMicrovmMachine};
use banlieue_aws::lambda_microvms::{MicrovmFilter, MicrovmState};
use banlieue_aws::{
    CredentialSource, LambdaMicrovmsApi, LambdaMicrovmsClient, StaticSource, WebIdentityConfig,
    WebIdentitySource,
};
use banlieue_cloud::leftovers::{Leftover, ensure_none_left};
use futures::FutureExt as _;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kube::api::{Api, DeleteParams, ListParams, PostParams};
use kube::config::KubeConfigOptions;
use kube::{Client, ResourceExt};
use serde_json::json;

const ENV_PROVIDER: &str = "BANLIEUE_E2E_PROVIDER";
const ENV_PROVIDER_NAMESPACE: &str = "BANLIEUE_E2E_PROVIDER_NAMESPACE";
const ENV_NAMESPACE: &str = "BANLIEUE_E2E_NAMESPACE";
const ENV_IMAGE: &str = "BANLIEUE_E2E_IMAGE";
const ENV_CLASS: &str = "BANLIEUE_E2E_CLASS";
const ENV_IMAGE_ARN: &str = "BANLIEUE_E2E_IMAGE_ARN";
const ENV_KUBE_CONTEXT: &str = "BANLIEUE_E2E_KUBE_CONTEXT";
const ENV_ISSUER: &str = "BANLIEUE_E2E_ISSUER";
const ENV_SUBJECT_ID: &str = "BANLIEUE_E2E_SUBJECT_ID";
const ENV_ROLE_ARN: &str = "AWS_ROLE_ARN";
const ENV_TOKEN_FILE: &str = "AWS_WEB_IDENTITY_TOKEN_FILE";
const ENV_REGION: &str = "AWS_REGION";
const OBSERVER_SESSION_NAME: &str = "banlieue-e2e-observer";
const DEFAULT_NAMESPACE: &str = "banlieue-system";
/// Claim issuer when `BANLIEUE_E2E_ISSUER` is unset: the claim subject
/// policy's shipped placeholder allowlist entry.
const DEFAULT_ISSUER: &str = "https://issuer.example.com";
/// Claim subject when `BANLIEUE_E2E_SUBJECT_ID` is unset.
const DEFAULT_SUBJECT_ID: &str = "e2e-subject-4d1a9c70";

/// Warm members. Two, not one: with one a refill and a claim look alike.
const WARM: u32 = 2;
/// Room for one replacement above the warm set: refill after a claim, and
/// surge-style recycling.
const MAX_REPLICAS: u32 = WARM + 1;
const MAX_SURGE: u32 = 1;
/// The pool's `provisioningTimeoutSeconds`: a launch is seconds.
const MEMBER_PROVISIONING_TIMEOUT_SECS: u64 = 600;
/// A claim's TTL that no MicroVM can serve: an hour past the longest a
/// MicroVM lives.
const UNSERVABLE_TTL_SECS: u64 = MAX_MAXIMUM_DURATION_SECONDS as u64 + 3600;
/// The bound claim's TTL: long enough that it never runs out mid-case.
const CLAIM_TTL_SECS: u64 = 1800;
/// How long after it starts a warm member of the recycling case is
/// recycled.
const RECYCLE_AFTER_SECS: u64 = 120;

/// Scheduling, the launches and `GuestReady` for the warm set.
const WARM_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// A claim binding, or one reporting that it waits.
const CLAIM_TIMEOUT: Duration = Duration::from_secs(2 * 60);
/// Every first-generation member recycled: [`RECYCLE_AFTER_SECS`], the
/// replacements' launches, and the pool's requeue.
const RECYCLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Terminate and the finalizers.
const DELETE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const POLL: Duration = Duration::from_secs(3);
const SUITE: &str = "e2e_pool_claim";
/// Every object this suite creates is named `e2e-lmvm-pool-...`.
const RUN_NAME_PREFIX: &str = "e2e-lmvm-pool";

fn optional(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn required(name: &str) -> String {
    optional(name).unwrap_or_else(|| {
        panic!("{name} is not set; see the module docs of tests/e2e_pool_claim.rs")
    })
}

fn run_prefix(case: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after the epoch")
        .subsec_nanos();
    format!("{RUN_NAME_PREFIX}-{case}-{:x}{nanos:x}", std::process::id())
}

fn condition_true(conditions: &[Condition], kind: &str) -> bool {
    conditions
        .iter()
        .any(|c| c.type_ == kind && c.status == "True")
}

/// Poll `check` every [`POLL`] until it returns `Some`, or panic naming
/// `what`.
async fn wait_for<T, F, Fut>(what: &str, timeout: Duration, mut check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let start = Instant::now();
    eprintln!("  ... {what}");
    loop {
        if let Some(v) = check().await {
            eprintln!("  ok {what} ({}s)", start.elapsed().as_secs());
            return v;
        }
        assert!(
            start.elapsed() < timeout,
            "timed out after {}s waiting for: {what}",
            timeout.as_secs()
        );
        tokio::time::sleep(POLL).await;
    }
}

struct Fixture {
    client: Client,
    namespace: String,
    provider: Provider,
    image: String,
    class: String,
    image_arn: String,
    observer: LambdaMicrovmsClient,
    prefix: String,
}

impl Fixture {
    /// Read every setting first, then check the cluster's side and build
    /// the observer, failing in seconds on anything missing.
    async fn load(case: &str) -> Self {
        let provider_name = required(ENV_PROVIDER);
        let image = required(ENV_IMAGE);
        let class = required(ENV_CLASS);
        let image_arn = required(ENV_IMAGE_ARN);
        let provider_namespace =
            optional(ENV_PROVIDER_NAMESPACE).unwrap_or_else(|| DEFAULT_NAMESPACE.to_string());
        let namespace = optional(ENV_NAMESPACE).unwrap_or_else(|| provider_namespace.clone());

        banlieue_tls::install_default_crypto_provider();
        let config = match optional(ENV_KUBE_CONTEXT) {
            Some(context) => kube::Config::from_kubeconfig(&KubeConfigOptions {
                context: Some(context.clone()),
                ..KubeConfigOptions::default()
            })
            .await
            .unwrap_or_else(|e| panic!("kubeconfig context {context}: {e}")),
            None => kube::Config::infer().await.unwrap_or_else(|e| {
                panic!("no kubeconfig: set KUBECONFIG or {ENV_KUBE_CONTEXT}: {e}")
            }),
        };
        let client = Client::try_from(config).expect("a client from the kubeconfig");
        let provider: Provider = Api::namespaced(client.clone(), &provider_namespace)
            .get(&provider_name)
            .await
            .unwrap_or_else(|e| panic!("Provider {provider_namespace}/{provider_name}: {e}"));
        assert_eq!(
            provider.spec.provider_class_ref.name, LAMBDA_MICROVMS_PROVIDER_CLASS,
            "{provider_name} is not a lambda-microvms Provider"
        );
        let region = provider
            .spec
            .connection
            .lambda_microvms
            .as_ref()
            .expect("the Provider's connection.lambdaMicrovms")
            .region
            .clone();
        assert!(
            provider
                .status
                .as_ref()
                .is_some_and(|s| !s.failure_domains.is_empty()),
            "Provider {provider_name} publishes no failure domain: is it Ready?"
        );
        let prefix = run_prefix(case);
        eprintln!("  namespace: {namespace}, prefix: {prefix}");
        Self {
            client,
            namespace,
            provider,
            image,
            class,
            image_arn,
            observer: observer(&region),
            prefix,
        }
    }

    fn api<K>(&self) -> Api<K>
    where
        K: kube::Resource<Scope = k8s_openapi::NamespaceResourceScope>,
        <K as kube::Resource>::DynamicType: Default,
    {
        Api::namespaced(self.client.clone(), &self.namespace)
    }

    fn name(&self, what: &str) -> String {
        format!("{}-{what}", self.prefix)
    }

    fn region(&self) -> String {
        self.provider
            .spec
            .connection
            .lambda_microvms
            .as_ref()
            .map(|c| c.region.clone())
            .unwrap_or_default()
    }

    /// Create the case's pool. `min_remaining` sets
    /// `minRemainingLifetimeSeconds`; `None` leaves the default.
    async fn make_pool(&self, pool: &str, min_remaining: Option<u64>) {
        let region = self.region();
        assert!(!region.is_empty(), "the Provider names no region");
        let mut spec = json!({
            "warmReplicas": WARM,
            "maxReplicas": MAX_REPLICAS,
            "maxSurge": MAX_SURGE,
            "provisioningTimeoutSeconds": MEMBER_PROVISIONING_TIMEOUT_SECS,
            "readiness": "GuestReady",
            "template": {
                "spec": {
                    "classRef": { "name": self.class },
                    "imageRef": { "name": self.image },
                    "placement": {
                        "failureDomainSelector": {
                            "matchExpressions": [
                                { "key": "name", "operator": "In", "values": [region] }
                            ]
                        }
                    },
                    "desiredPowerState": "PoweredOn",
                    "migrationPolicy": "never"
                }
            }
        });
        if let Some(secs) = min_remaining {
            spec["minRemainingLifetimeSeconds"] = json!(secs);
        }
        let obj: VirtualMachinePool = serde_json::from_value(json!({
            "apiVersion": "banlieue.io/v1alpha1",
            "kind": "VirtualMachinePool",
            "metadata": { "name": pool },
            "spec": spec,
        }))
        .expect("pool fixture");
        self.api::<VirtualMachinePool>()
            .create(&PostParams::default(), &obj)
            .await
            .unwrap_or_else(|e| panic!("creating pool {pool}: {e}"));
    }

    async fn make_claim(&self, claim: &str, pool: &str, ttl: u64) {
        let obj: VirtualMachineClaim = serde_json::from_value(json!({
            "apiVersion": "banlieue.io/v1alpha1",
            "kind": "VirtualMachineClaim",
            "metadata": { "name": claim },
            "spec": {
                "poolRef": { "name": pool },
                "subject": {
                    "issuer": optional(ENV_ISSUER).unwrap_or_else(|| DEFAULT_ISSUER.into()),
                    "id": optional(ENV_SUBJECT_ID).unwrap_or_else(|| DEFAULT_SUBJECT_ID.into()),
                },
                "ttlSeconds": ttl,
            },
        }))
        .expect("claim fixture");
        self.api::<VirtualMachineClaim>()
            .create(&PostParams::default(), &obj)
            .await
            .unwrap_or_else(|e| panic!("creating claim {claim}: {e}"));
    }

    /// The pool's members, by its label: `(name, claimed)`.
    async fn members(&self, pool: &str) -> Vec<(String, bool)> {
        self.api::<VirtualMachine>()
            .list(&ListParams::default().labels(&format!("{LABEL_POOL}={pool}")))
            .await
            .map(|l| {
                l.items
                    .into_iter()
                    .filter(|vm| vm.metadata.deletion_timestamp.is_none())
                    .map(|vm| {
                        let claimed = vm.labels().contains_key(LABEL_CLAIM);
                        (vm.name_any(), claimed)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Unclaimed members, sorted.
    async fn warm_members(&self, pool: &str) -> BTreeSet<String> {
        self.members(pool)
            .await
            .into_iter()
            .filter(|(_, claimed)| !claimed)
            .map(|(name, _)| name)
            .collect()
    }

    /// Wait for `Warm=True` with at least [`WARM`] available.
    async fn wait_warm(&self, pool: &str, what: &str, timeout: Duration) {
        wait_for(what, timeout, || async {
            let st = self
                .api::<VirtualMachinePool>()
                .get(pool)
                .await
                .ok()?
                .status?;
            (st.available >= WARM && condition_true(&st.conditions, pool_condition_types::WARM))
                .then_some(())
        })
        .await;
    }

    /// The machine the controller made for the `VirtualMachine` `vm`.
    async fn machine_of(&self, vm: &str) -> Option<LambdaMicrovmMachine> {
        self.api::<LambdaMicrovmMachine>()
            .list(&ListParams::default())
            .await
            .ok()?
            .items
            .into_iter()
            .find(|m| {
                m.owner_references()
                    .iter()
                    .any(|o| o.kind == "VirtualMachine" && o.name == vm)
            })
    }

    /// The MicroVM ID `vm`'s machine records, waiting for it.
    async fn microvm_of(&self, vm: &str) -> String {
        wait_for(
            &format!("{vm}'s machine to record a MicroVM"),
            WARM_TIMEOUT,
            || async { self.machine_of(vm).await?.status?.microvm_id },
        )
        .await
    }

    /// A warm member is one `RUNNING` MicroVM with an expiry, and its
    /// `VirtualMachine` carries the account's endpoint as `ExternalDNS`.
    async fn check_member(&self, vm: &str) -> String {
        let id = self.microvm_of(vm).await;
        let live = self
            .observer
            .get_microvm(&id)
            .await
            .unwrap_or_else(|e| panic!("observer: GetMicrovm {id}: {e}"))
            .unwrap_or_else(|| panic!("member {vm}'s MicroVM {id} does not exist"));
        assert_eq!(live.state, MicrovmState::Running, "member {vm}'s MicroVM");
        let st = self
            .api::<VirtualMachine>()
            .get(vm)
            .await
            .unwrap_or_else(|e| panic!("VirtualMachine {vm}: {e}"))
            .status
            .unwrap_or_else(|| panic!("VirtualMachine {vm} has no status"));
        assert!(
            condition_true(&st.conditions, condition_types::GUEST_READY),
            "{vm} is warm but not GuestReady"
        );
        // The service reports milliseconds; a Kubernetes `Time` keeps whole
        // seconds.
        assert_eq!(
            st.expires_at.map(|t| t.0.as_second()),
            live.expires_at().map(|at| at.as_second()),
            "{vm}'s expiresAt is the account's, to the second"
        );
        assert!(
            st.addresses
                .iter()
                .any(|a| a.address_type == MachineAddressType::ExternalDNS
                    && a.address == live.endpoint),
            "{vm} does not carry its endpoint {} as ExternalDNS",
            live.endpoint
        );
        id
    }

    /// Wait until the MicroVM `id` is terminated or gone.
    async fn wait_ended(&self, id: &str) {
        wait_for(
            &format!("MicroVM {id} to be terminated"),
            DELETE_TIMEOUT,
            || async {
                match self.observer.get_microvm(id).await.ok()? {
                    None => Some(()),
                    Some(vm) => vm.state.is_ending().then_some(()),
                }
            },
        )
        .await;
    }

    /// The cost guard: fails, naming each, on a live MicroVM of the image
    /// that no machine in the cluster records. Never deletes anything.
    async fn refuse_leftovers(&self) {
        let recorded: BTreeSet<String> = Api::<LambdaMicrovmMachine>::all(self.client.clone())
            .list(&ListParams::default())
            .await
            .unwrap_or_else(|e| panic!("{SUITE}: listing LambdaMicrovmMachines: {e}"))
            .items
            .into_iter()
            .filter_map(|m| m.status.and_then(|s| s.microvm_id))
            .collect();
        let found: Vec<Leftover> = self
            .observer
            .list_microvms(&MicrovmFilter::image(&self.image_arn))
            .await
            .unwrap_or_else(|e| panic!("{SUITE}: listing the image's MicroVMs: {e}"))
            .into_iter()
            .filter(|m| !m.state.is_ending() && !recorded.contains(&m.microvm_id))
            .map(|m| Leftover::new("microvm", &m.microvm_id, m.state.as_str()))
            .collect();
        if let Err(message) = ensure_none_left(SUITE, &self.image_arn, &found) {
            panic!("{message}");
        }
    }

    /// Delete this case's claims and pool, wait for every member to go, and
    /// report any MicroVM seen in the run that is still alive.
    async fn teardown(&self, pool: &str, seen: &BTreeSet<String>) -> Vec<String> {
        eprintln!("  tearing down {}", self.prefix);
        let claims = self.api::<VirtualMachineClaim>();
        if let Ok(list) = claims.list(&ListParams::default()).await {
            for c in list
                .into_iter()
                .filter(|c| c.name_any().starts_with(&self.prefix))
            {
                let _ = claims
                    .delete(&c.name_any(), &DeleteParams::background())
                    .await;
            }
        }
        let _ = self
            .api::<VirtualMachinePool>()
            .delete(pool, &DeleteParams::background())
            .await;
        // Claimed members are re-parented to their claim, unclaimed ones are
        // the pool's: both go with their owner. Every MicroVM this run saw
        // (plus any recorded by a member still listed) must end.
        let mut ids = seen.clone();
        for (vm, _) in self.members(pool).await {
            if let Some(id) = self
                .machine_of(&vm)
                .await
                .and_then(|m| m.status)
                .and_then(|s| s.microvm_id)
            {
                ids.insert(id);
            }
        }
        let start = Instant::now();
        let mut left = Vec::new();
        for id in ids {
            loop {
                match self.observer.get_microvm(&id).await {
                    Ok(None) => break,
                    Ok(Some(vm)) if vm.state.is_ending() => break,
                    _ if start.elapsed() >= DELETE_TIMEOUT => {
                        left.push(id.clone());
                        break;
                    }
                    _ => tokio::time::sleep(POLL).await,
                }
            }
        }
        left
    }
}

/// The observer: an operator's session, or a role assumed by web identity.
fn observer(region: &str) -> LambdaMicrovmsClient {
    if let Some(env_region) = optional(ENV_REGION) {
        assert_eq!(
            env_region, region,
            "{ENV_REGION} differs from the Provider's region: unset it"
        );
    }
    let region_owned = region.to_string();
    let lookup = move |name: &str| {
        if name == ENV_REGION {
            return Some(region_owned.clone());
        }
        optional(name)
    };
    let source: Arc<dyn CredentialSource> =
        if optional(ENV_ROLE_ARN).is_some() && optional(ENV_TOKEN_FILE).is_some() {
            let config = WebIdentityConfig::from_lookup(&lookup, OBSERVER_SESSION_NAME)
                .expect("observer web identity settings");
            Arc::new(WebIdentitySource::new(config).expect("observer web identity"))
        } else {
            Arc::new(StaticSource::from_lookup(&lookup).expect("observer session credentials"))
        };
    LambdaMicrovmsClient::new(region, source).expect("observer Lambda MicroVMs client")
}

/// The two cases.
#[derive(Clone, Copy)]
enum Case {
    Claim,
    Recycle,
}

impl Case {
    fn label(self) -> &'static str {
        match self {
            Self::Claim => "claim",
            Self::Recycle => "recycle",
        }
    }
}

/// Run `case` against a fresh pool, then always tear down and fail on any
/// MicroVM left running.
async fn with_pool(case: Case) {
    let fx = Fixture::load(case.label()).await;
    fx.refuse_leftovers().await;
    let pool = fx.name("pool");
    let mut seen = BTreeSet::new();
    let outcome = match case {
        Case::Claim => {
            std::panic::AssertUnwindSafe(claim_case(&fx, &pool, &mut seen))
                .catch_unwind()
                .await
        }
        Case::Recycle => {
            std::panic::AssertUnwindSafe(recycle_case(&fx, &pool, &mut seen))
                .catch_unwind()
                .await
        }
    };
    let left = fx.teardown(&pool, &seen).await;
    if let Err(payload) = outcome {
        for id in &left {
            eprintln!("  !! LEFT IN THE ACCOUNT: microvm {id}");
        }
        std::panic::resume_unwind(payload);
    }
    assert!(
        left.is_empty(),
        "the case passed but left MicroVMs {left:?}"
    );
}

#[tokio::test]
#[ignore = "needs a cluster running banlieue and an AWS account: see the module docs"]
async fn a_pool_of_microvms_warms_hands_one_out_and_refills() {
    with_pool(Case::Claim).await;
}

async fn claim_case(fx: &Fixture, pool: &str, seen: &mut BTreeSet<String>) {
    fx.make_pool(pool, None).await;
    fx.wait_warm(pool, "the pool to reach Warm", WARM_TIMEOUT)
        .await;
    let first = fx.warm_members(pool).await;
    assert_eq!(first.len() as u32, WARM, "warm members: {first:?}");
    for vm in &first {
        seen.insert(fx.check_member(vm).await);
    }

    // --- a TTL no member can outlive: waits, as for an empty pool -----------
    let long = fx.name("long");
    fx.make_claim(&long, pool, UNSERVABLE_TTL_SECS).await;
    wait_for(
        "the long claim to wait with NoMemberAvailable",
        CLAIM_TIMEOUT,
        || async {
            let st = fx
                .api::<VirtualMachineClaim>()
                .get(&long)
                .await
                .ok()?
                .status?;
            let waiting = st.phase == ClaimPhase::Pending
                && st.virtual_machine_ref.is_none()
                && st.conditions.iter().any(|c| {
                    c.type_ == pool_condition_types::BOUND
                        && c.status == "False"
                        && c.reason == pool_condition_reasons::NO_MEMBER_AVAILABLE
                });
            waiting.then_some(())
        },
    )
    .await;
    assert_eq!(
        fx.warm_members(pool).await,
        first,
        "the long claim took no member"
    );
    fx.api::<VirtualMachineClaim>()
        .delete(&long, &DeleteParams::background())
        .await
        .unwrap_or_else(|e| panic!("deleting claim {long}: {e}"));

    // --- a claim it can serve: bound, with the endpoint ---------------------
    let claim = fx.name("claim");
    fx.make_claim(&claim, pool, CLAIM_TTL_SECS).await;
    let member = wait_for("the claim to bind a member", CLAIM_TIMEOUT, || async {
        let st = fx
            .api::<VirtualMachineClaim>()
            .get(&claim)
            .await
            .ok()?
            .status?;
        (st.phase == ClaimPhase::Bound).then_some(())?;
        st.virtual_machine_ref.map(|r| r.name)
    })
    .await;
    assert!(first.contains(&member), "bound {member}, not a warm member");
    let claimed_id = fx.microvm_of(&member).await;
    let endpoint = fx
        .observer
        .get_microvm(&claimed_id)
        .await
        .expect("observer")
        .expect("the claimed MicroVM exists")
        .endpoint;
    let addresses = wait_for(
        "the claim to publish the member's endpoint",
        CLAIM_TIMEOUT,
        || async {
            let st = fx
                .api::<VirtualMachineClaim>()
                .get(&claim)
                .await
                .ok()?
                .status?;
            (!st.addresses.is_empty()).then_some(st.addresses)
        },
    )
    .await;
    assert!(
        addresses
            .iter()
            .any(|a| a.address_type == MachineAddressType::ExternalDNS && a.address == endpoint),
        "the claim's addresses {addresses:?} do not carry the endpoint {endpoint}"
    );

    // --- refill: a new member, warm ----------------------------------------
    let refilled = wait_for("the pool to refill", WARM_TIMEOUT, || async {
        let warm = fx.warm_members(pool).await;
        let fresh: Vec<String> = warm.difference(&first).cloned().collect();
        (warm.len() as u32 >= WARM && !fresh.is_empty()).then_some(fresh)
    })
    .await;
    fx.wait_warm(pool, "the pool to be Warm again", WARM_TIMEOUT)
        .await;
    for vm in &refilled {
        seen.insert(fx.check_member(vm).await);
    }

    // --- release: the claimed MicroVM ends ----------------------------------
    fx.api::<VirtualMachineClaim>()
        .delete(&claim, &DeleteParams::background())
        .await
        .unwrap_or_else(|e| panic!("deleting claim {claim}: {e}"));
    wait_for("the claimed member to be gone", DELETE_TIMEOUT, || async {
        fx.api::<VirtualMachine>()
            .get_opt(&member)
            .await
            .ok()?
            .is_none()
            .then_some(())
    })
    .await;
    fx.wait_ended(&claimed_id).await;
}

#[tokio::test]
#[ignore = "needs a cluster running banlieue and an AWS account: see the module docs"]
async fn warm_microvms_are_recycled_before_they_expire() {
    with_pool(Case::Recycle).await;
}

async fn recycle_case(fx: &Fixture, pool: &str, seen: &mut BTreeSet<String>) {
    let min_remaining = u64::from(MAX_MAXIMUM_DURATION_SECONDS) - RECYCLE_AFTER_SECS;
    fx.make_pool(pool, Some(min_remaining)).await;
    fx.wait_warm(pool, "the pool to reach Warm", WARM_TIMEOUT)
        .await;
    let first = fx.warm_members(pool).await;
    assert!(!first.is_empty(), "no warm member");
    let mut first_ids = Vec::new();
    for vm in &first {
        let id = fx.check_member(vm).await;
        let machine = fx.machine_of(vm).await.expect("the member's machine");
        assert_eq!(
            machine.spec.maximum_duration_seconds, MAX_MAXIMUM_DURATION_SECONDS,
            "the recycle trick assumes the controller's default maximum duration"
        );
        seen.insert(id.clone());
        first_ids.push(id);
    }

    // Every first-generation member is recycled, with replacements warm.
    let replacements = wait_for(
        "every first-generation member to be recycled",
        RECYCLE_TIMEOUT,
        || async {
            let members: BTreeSet<String> = fx
                .members(pool)
                .await
                .into_iter()
                .map(|(name, _)| name)
                .collect();
            members.is_disjoint(&first).then_some(members)
        },
    )
    .await;
    fx.wait_warm(pool, "the pool to be Warm after recycling", WARM_TIMEOUT)
        .await;
    for vm in fx.warm_members(pool).await {
        if let Some(id) = fx
            .machine_of(&vm)
            .await
            .and_then(|m| m.status)
            .and_then(|s| s.microvm_id)
        {
            seen.insert(id);
        }
    }
    eprintln!("  recycled {first:?} into {replacements:?}");
    for id in &first_ids {
        fx.wait_ended(id).await;
    }
}
